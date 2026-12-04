//! 异步任务：插件干耗时活（网络抓取等）不走阻塞调用。
//!
//! 模型（architecture.md §2.5）：
//! - 插件脚本 `task_run(kind, payload)` → 立即拿到 task_id（不阻塞）；
//! - 宿主启动时 `add_task_runner`（按 kind 精确注册，roadmap §4.4）或
//!   `set_task_runner`（注册兜底 runner——先查精确 kind，未命中且兜底
//!   runner supports 时用它，兼容旧宿主与旧测试）；
//! - 后台线程跑完把结果推回 [`TaskBoard`]（途中可覆写 `run_with_progress`
//!   推送进度，roadmap P1-1）；
//! - 宿主（UI 轮询/空闲钩子，任意线程）调 `PluginHost::poll_tasks()`，
//!   先回投进度 `on_task_progress(#{task_id, tag, frac, msg})`，再回投
//!   插件 `on_task_done(task_id, #{ ok, value | error })`；
//! - 什么时候泵由宿主定：有帧循环的每帧调；没有的可设 [`TaskWakeFn`]，
//!   结果 / 进度一入队就被通知。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::plugin::{lock, lock_read, lock_write};

/// 宿主实现的后台执行器：按 kind 分派（如 "http-get" 真抓取、
/// "fake-fetch" 测试模拟）。在后台线程调用，必须 Send + Sync。
pub trait TaskRunner: Send + Sync {
    /// Err 升为 serde_json::Value（roadmap §2.1 P0-2 结构化错误）：
    /// 建议形态 `{"code": "...", "message": "...", "data": {...}}`，
    /// 插件脚本侧 `res.error` 因此是 map 或 string 双形态（旧 runner
    /// 返回的纯字符串经 [`Value::String`] 包装天然兼容）。消灭脚本侧
    /// `msg.contains("SS_NO_CRED")` 式错误字符串嗅探。
    fn run(&self, kind: &str, payload: &Value) -> Result<Value, Value>;

    /// 带进度推送的执行（roadmap P1-1）。default 直接转 [`Self::run`]：
    /// 旧 runner 零改动即兼容；要报进度的 runner 覆写本方法，途中任意
    /// 次调用 `progress(frac 0.0..=1.0, msg)` 即可（高频通道，宿主只在
    /// 插件实现了 on_task_progress 时回投）。
    fn run_with_progress(
        &self,
        kind: &str,
        payload: &Value,
        progress: &dyn Fn(f64, String),
    ) -> Result<Value, Value> {
        let _ = progress;
        self.run(kind, payload)
    }

    /// 带取消令牌的执行（任务中心实际调用的入口）。default 忽略令牌转
    /// [`Self::run_with_progress`]；长任务覆写本方法，途中查
    /// `cancel.is_cancelled()` 提前收工——用户取消后后台不再白跑，宿主
    /// 注入的线程池也不会被已取消的任务占着。
    fn run_with_cancel(
        &self,
        kind: &str,
        payload: &Value,
        progress: &dyn Fn(f64, String),
        cancel: &TaskCancel,
    ) -> Result<Value, Value> {
        let _ = cancel;
        self.run_with_progress(kind, payload, progress)
    }

    /// 该任务要访问的网络 URL（roadmap §2.1 P1-3 出站声明统一门）。
    /// None = 非网络任务，不受 net 权限 / manifest net_urls 白名单约束。
    /// 提交点统一校验：定制 kind 与内置 "http" 走同一道门，绕不过
    /// 出站声明。URL 含可变段（哈希/凭据查询串）时返回截到固定前缀
    /// 的模板即可——校验目标是「域名是否在声明清单内」，不是逐字节
    /// 比对（也免了把凭据泄进报错日志）。
    fn net_decl(&self, _kind: &str, _payload: &Value) -> Option<String> {
        None
    }

    /// 是否支持某 kind；不支持则 `task_run` 在调用线程同步报错（不发任务）。
    fn supports(&self, kind: &str) -> bool {
        let _ = kind;
        true
    }
}

/// 任务回投的唤醒回调：任务结果 / 进度事件入队之后，在入队的线程（任务
/// 线程）上被调用，调用时不持有任务队列的锁。
///
/// 只做「通知宿主去泵」的事：别阻塞、别做重活（它占着刚跑完任务的那个
/// 线程）。典型接法是往宿主自己的调度器发个信号（通道 / Notify / 事件
/// 循环），由宿主的线程去调 `PluginHost::poll_tasks`。进度事件也会触发
/// （否则长任务的进度要等到完成才回投），所以它可能是高频的，多个任务
/// 线程也可能同时调它。它和 `poll_tasks` 的结果不是一一对应：别的线程
/// 可能已经泵走了、任务可能已被取消、插件可能已卸载——醒来后空泵是
/// 正常的。
pub type TaskWakeFn = Arc<dyn Fn() + Send + Sync>;

/// 任务在后台跑的一段闭包。
pub type TaskJob = Box<dyn FnOnce() + Send + 'static>;

/// 后台执行器：任务中心把每个任务的闭包交给它去跑。默认每个任务一个
/// OS 线程（[`ThreadExecutor`]）；宿主可换成线程池或 async 运行时
/// （`PluginHost::set_task_executor`），任务于是有并发上限。
pub trait TaskExecutor: Send + Sync {
    fn spawn(&self, job: TaskJob);
}

/// 默认执行器：每个任务一个 OS 线程。
#[derive(Debug, Clone, Copy, Default)]
pub struct ThreadExecutor;

impl TaskExecutor for ThreadExecutor {
    fn spawn(&self, job: TaskJob) {
        std::thread::spawn(job);
    }
}

/// 取消令牌：`task_cancel` 置位，runner 在 [`TaskRunner::run_with_cancel`]
/// 里查 `is_cancelled()`。置位后结果不再回投，但后台线程无法强杀——
/// 停下来靠 runner 自己配合。
#[derive(Debug, Clone, Default)]
pub struct TaskCancel(Arc<AtomicBool>);

impl TaskCancel {
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    fn cancel(&self) -> bool {
        !self.0.swap(true, Ordering::SeqCst)
    }
}

/// 一条任务进度事件（TaskBoard 进度车道；poll_tasks 回投
/// on_task_progress 后即取走，不落盘不积累）。
#[derive(Debug, Clone)]
pub struct ProgressEvent {
    pub task_id: u64,
    pub plugin_id: String,
    /// task_run 第三参的发起方标记（与 [`TaskOutcome::tag`] 同口径）。
    pub tag: String,
    /// 0.0..=1.0；runner 自律，宿主不做 clamp（展示层自行兜底）。
    pub frac: f64,
    pub msg: String,
}

/// 单个已完成任务的结果（由 poll_tasks 交给插件后也返回给宿主展示）。
#[derive(Debug, Clone)]
pub struct TaskOutcome {
    pub task_id: u64,
    pub plugin_id: String,
    pub kind: String,
    /// task_run 第三参的发起方标记（arity-2 旧调用为空串）。
    /// 脚本侧 on_task_done 的 res.tag，用来在一个回调里分派多个并发任务，
    /// 替代两个真实插件逼出的 stage 字符串状态机。
    pub tag: String,
    pub ok: bool,
    /// ok=true 时是结果值；ok=false 时是错误值（结构化 map 或字符串，
    /// 与 [`TaskRunner::run`] 的 Err 同口径）。
    pub value: Value,
}

/// 后台线程与泵线程（`poll_tasks`）之间的结果中转。
#[derive(Default)]
pub(crate) struct TaskBoard {
    next_id: AtomicU64,
    completed: Mutex<Vec<TaskOutcome>>,
    /// 进度车道（roadmap P1-1）：与完成结果分开排队，poll_tasks 先
    /// 回投进度再回投完成——同一任务的 frac 时间线不会被完成事件插队。
    progress: Mutex<Vec<ProgressEvent>>,
    /// 各任务的取消令牌：`register` 登记，`cancel` 置位，完成结果被
    /// drain 取走时同步移除，表不增长。
    cancels: Mutex<HashMap<u64, TaskCancel>>,
    /// 带截止时间的任务（[`TaskCenter::set_task_timeout`]）：看门狗线程到点
    /// 给它们结算超时。
    deadlines: Mutex<HashMap<u64, Deadline>>,
    /// 已经结算过的任务：之后 runner 才交回的结果丢弃。任务被泵走后表项
    /// 留到 runner 交回为止，所以卡死的 runner 各留一个表项。
    settled: Mutex<HashSet<u64>>,
    /// 看门狗线程：有带截止时间的任务时才启动，没有时挂起。
    watchdog: Mutex<Option<std::thread::JoinHandle<()>>>,
    closed: AtomicBool,
    deadline_changed: Condvar,
    /// 唤醒回调（[`TaskWakeFn`]）：结果 / 进度入队后调用。
    wake: RwLock<Option<TaskWakeFn>>,
}

/// 一个任务的截止时间和结算超时要用的身份信息。
#[derive(Clone)]
struct Deadline {
    at: Instant,
    timeout_ms: u128,
    plugin_id: String,
    kind: String,
    tag: String,
}

/// 看门狗线程的主体：睡到最早的截止时间，把到期的任务结算掉。
fn watchdog_loop(board: Arc<TaskBoard>) {
    let mut deadlines = board.deadlines.lock().unwrap();
    loop {
        if board.closed.load(Ordering::Acquire) {
            return;
        }
        let now = Instant::now();
        let Some(earliest) = deadlines.values().map(|d| d.at).min() else {
            deadlines = board.deadline_changed.wait(deadlines).unwrap();
            continue;
        };
        if earliest > now {
            let (guard, _) = board
                .deadline_changed
                .wait_timeout(deadlines, earliest - now)
                .unwrap();
            deadlines = guard;
            continue;
        }
        let expired: Vec<(u64, Deadline)> = deadlines
            .iter()
            .filter(|(_, d)| d.at <= now)
            .map(|(id, d)| (*id, d.clone()))
            .collect();
        for (id, _) in &expired {
            deadlines.remove(id);
        }
        drop(deadlines);
        for (id, deadline) in expired {
            board.settle_timeout(id, &deadline);
        }
        deadlines = board.deadlines.lock().unwrap();
    }
}

impl TaskBoard {
    pub fn new() -> Self {
        Self::default()
    }

    fn alloc_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    fn push(&self, outcome: TaskOutcome) {
        {
            let mut deadlines = self.deadlines.lock().unwrap();
            deadlines.remove(&outcome.task_id);
        }
        self.deadline_changed.notify_one();
        let mut completed = self.completed.lock().unwrap();
        // 超时之后才交回的结果：不进队列，表项到这里可以清了
        if self.settled.lock().unwrap().remove(&outcome.task_id) {
            return;
        }
        completed.push(outcome);
        drop(completed);
        self.wake();
    }

    /// 登记截止时间，看门狗线程没在跑就启动它。
    fn add_deadline(self: &Arc<Self>, task_id: u64, deadline: Deadline) {
        self.deadlines.lock().unwrap().insert(task_id, deadline);
        self.deadline_changed.notify_one();
        let mut watchdog = self.watchdog.lock().unwrap();
        if watchdog.as_ref().is_none_or(|handle| handle.is_finished()) {
            // 起不来线程不算任务的错：任务照跑，只是这次没有超时
            if let Ok(handle) = std::thread::Builder::new()
                .name("pluginkit-task-watchdog".into())
                .spawn({
                    let board = Arc::clone(self);
                    move || watchdog_loop(board)
                })
            {
                *watchdog = Some(handle);
            } else {
                tracing::warn!("任务看门狗线程启动失败，带超时的任务这次不会被结算");
            }
        }
    }

    /// 停掉看门狗线程（任务中心销毁时）。
    fn shutdown_watchdog(&self) {
        self.closed.store(true, Ordering::Release);
        self.deadline_changed.notify_one();
        if let Some(handle) = self.watchdog.lock().unwrap().take() {
            let _ = handle.join();
        }
    }

    /// 截止时间到了，给任务结算超时。runner 已经交回结果的（还没被泵走）
    /// 不动；用户已经取消的只拦下之后的结果，不再回投超时。
    fn settle_timeout(&self, task_id: u64, deadline: &Deadline) {
        // 先摘令牌：令牌表里留着「已置位」的项，泵会把超时结果当成已取消
        // 的任务丢掉
        let mut cancels = self.cancels.lock().unwrap();
        let token = cancels.remove(&task_id);
        let user_cancelled = token.as_ref().is_some_and(TaskCancel::is_cancelled);
        if let Some(token) = token {
            token.cancel();
        }
        let mut completed = self.completed.lock().unwrap();
        let already_done = completed.iter().any(|o| o.task_id == task_id);
        if !already_done {
            self.settled.lock().unwrap().insert(task_id);
        }
        if already_done || user_cancelled {
            return;
        }
        completed.push(TaskOutcome {
            task_id,
            plugin_id: deadline.plugin_id.clone(),
            kind: deadline.kind.clone(),
            tag: deadline.tag.clone(),
            ok: false,
            value: serde_json::json!({
                "code": "timeout",
                "message": format!(
                    "任务超时：类型 {:?} 超过 {} 毫秒",
                    deadline.kind, deadline.timeout_ms
                ),
            }),
        });
        drop(completed);
        drop(cancels);
        self.wake();
    }

    fn push_progress(&self, ev: ProgressEvent) {
        self.progress.lock().unwrap().push(ev);
        self.wake();
    }

    fn has_pending(&self) -> bool {
        !self.progress.lock().unwrap().is_empty() || !self.completed.lock().unwrap().is_empty()
    }

    /// 先克隆出回调再调用：不在持锁时跑宿主代码。
    fn wake(&self) {
        let wake = self.wake.read().unwrap().clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    fn register(&self, task_id: u64) -> TaskCancel {
        self.cancels
            .lock()
            .unwrap()
            .entry(task_id)
            .or_default()
            .clone()
    }

    fn cancel(&self, task_id: u64) -> bool {
        self.cancels
            .lock()
            .unwrap()
            .get(&task_id)
            .is_some_and(TaskCancel::cancel)
    }

    /// 取走进度事件；已取消任务的进度同任务 id 丢弃（与完成结果同语义：
    /// 用户都取消了，进度条更新没有意义）。不从令牌表移除——完成结果
    /// drain 时统一清理（进度事件先于完成结果，表项必然还在）。
    pub(crate) fn drain_progress(&self) -> Vec<ProgressEvent> {
        let cancels = self.cancels.lock().unwrap();
        let settled = self.settled.lock().unwrap();
        let mut progress = self.progress.lock().unwrap();
        progress
            .drain(..)
            .filter(|e| {
                !settled.contains(&e.task_id)
                    && !cancels
                        .get(&e.task_id)
                        .is_some_and(TaskCancel::is_cancelled)
            })
            .collect()
    }

    fn drain(&self) -> Vec<TaskOutcome> {
        let mut cancels = self.cancels.lock().unwrap();
        let mut completed = self.completed.lock().unwrap();
        let mut kept = Vec::new();
        for o in completed.drain(..) {
            if cancels
                .remove(&o.task_id)
                .is_some_and(|cancel| cancel.is_cancelled())
            {
                continue; // 已取消：结果静默丢弃
            }
            kept.push(o);
        }
        kept
    }
}

/// 运行中的任务簿记（内部可变：任意线程可提交，任意线程可泵）：
/// pending 记 task_id → 插件（task_cancel 校验归属用）；
/// runners 是按 kind 精确注册的执行器表（roadmap §4.4）；
/// runner 是兜底执行器（set_task_runner 的旧语义，见 resolve_runner）。
pub(crate) struct TaskCenter {
    pub board: Arc<TaskBoard>,
    pub runner: RwLock<Option<Arc<dyn TaskRunner>>>,
    pub runners: RwLock<HashMap<String, Arc<dyn TaskRunner>>>,
    pub pending: Mutex<HashMap<u64, String>>,
    /// 宿主描述文件声明的任务类型（`HostDescriptor::install`）：报错时
    /// 区分「宿主没声明」和「声明了没接」。
    pub declared_kinds: RwLock<Vec<String>>,
    /// 宿主描述文件给任务类型声明的权限（`HostDescriptor::install`）：这类
    /// 任务提交点要求插件持有它。
    kind_permissions: RwLock<HashMap<String, String>>,
    /// 各任务类型的超时（[`Self::set_task_timeout`]）。
    timeouts: RwLock<HashMap<String, Duration>>,
    /// 宿主给任务类型声明的 payload schema（[`Self::set_payload_schema`]）。
    payload_schemas: RwLock<HashMap<String, Arc<Value>>>,
    /// 后台执行器（[`TaskExecutor`]）：任务闭包交给它跑。
    executor: RwLock<Arc<dyn TaskExecutor>>,
    /// 单插件未回投任务数上限（`SandboxPolicy::max_pending_tasks_per_plugin`）。
    /// 默认一任务一线程，没有上限时循环 task_run 就是循环建线程。
    max_pending_per_plugin: usize,
}

impl TaskCenter {
    pub fn new() -> Self {
        let max_pending_per_plugin =
            crate::policy::SandboxPolicy::default().max_pending_tasks_per_plugin;
        Self {
            board: Arc::new(TaskBoard::new()),
            runner: RwLock::new(None),
            runners: RwLock::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            declared_kinds: RwLock::new(Vec::new()),
            kind_permissions: RwLock::new(HashMap::new()),
            timeouts: RwLock::new(HashMap::new()),
            payload_schemas: RwLock::new(HashMap::new()),
            executor: RwLock::new(Arc::new(ThreadExecutor)),
            max_pending_per_plugin,
        }
    }

    /// 记下宿主描述文件声明的任务类型及其所需权限（`HostDescriptor::install`）。
    pub fn declare_kinds(
        &self,
        kinds: Vec<String>,
        permissions: HashMap<String, String>,
        timeouts: HashMap<String, Duration>,
        payload_schemas: HashMap<String, Value>,
    ) {
        *lock_write(&self.declared_kinds) = kinds;
        *lock_write(&self.kind_permissions) = permissions;
        *lock_write(&self.timeouts) = timeouts;
        *lock_write(&self.payload_schemas) = payload_schemas
            .into_iter()
            .map(|(kind, schema)| (kind, Arc::new(schema)))
            .collect();
    }

    /// 设 / 撤某类任务的 payload schema。schema 用了不支持的关键字时报错。
    pub fn set_payload_schema(&self, kind: &str, schema: Option<Value>) -> Result<(), String> {
        if let Some(schema) = &schema {
            crate::schema::check_supported(schema)
                .map_err(|e| format!("任务类型 {kind:?} 的 payload_schema: {e}"))?;
        }
        let mut schemas = lock_write(&self.payload_schemas);
        match schema {
            Some(schema) => {
                schemas.insert(kind.to_string(), Arc::new(schema));
            }
            None => {
                schemas.remove(kind);
            }
        }
        Ok(())
    }

    /// 这类任务的 payload schema；宿主没声明返回 None。
    pub fn payload_schema(&self, kind: &str) -> Option<Arc<Value>> {
        lock_read(&self.payload_schemas).get(kind).cloned()
    }

    /// 这类任务要求的权限；宿主没声明返回 None。
    pub fn required_permission(&self, kind: &str) -> Option<String> {
        lock_read(&self.kind_permissions).get(kind).cloned()
    }

    /// 换后台执行器（`PluginHost::set_task_executor`）。
    pub fn set_executor(&self, executor: Arc<dyn TaskExecutor>) {
        *lock_write(&self.executor) = executor;
    }

    /// 设 / 撤某类任务的超时（`PluginHost::set_task_timeout`）。
    pub fn set_task_timeout(&self, kind: &str, timeout: Option<Duration>) {
        let mut timeouts = lock_write(&self.timeouts);
        match timeout {
            Some(timeout) => {
                timeouts.insert(kind.to_string(), timeout);
            }
            None => {
                timeouts.remove(kind);
            }
        }
    }

    /// 单插件未回投任务数上限（`PluginHost::with_storage` 按策略设）。
    pub fn set_max_pending_per_plugin(&mut self, max: usize) {
        self.max_pending_per_plugin = max;
    }

    /// 设 / 撤唤醒回调（见 [`TaskWakeFn`]）。装上之前已入队的结果不会再
    /// 有通知——有积压就补发一次，宿主不会干等。
    pub fn set_wake(&self, wake: Option<TaskWakeFn>) {
        *self.board.wake.write().unwrap() = wake;
        if self.board.has_pending() {
            self.board.wake();
        }
    }

    /// 按 kind 精确注册执行器（同名覆盖）。多来源解耦：rhai-httpx 提供
    /// "http"、宿主业务提供自己的 kind，互不干扰。
    pub fn add_runner(&self, kind: &str, runner: Arc<dyn TaskRunner>) {
        lock_write(&self.runners).insert(kind.to_string(), runner);
    }

    /// 解析某 kind 的执行器：先查精确注册表，未命中且兜底 runner
    /// supports 时用兜底（set_task_runner 的旧宿主兼容语义）。
    pub fn resolve_runner(&self, kind: &str) -> Option<Arc<dyn TaskRunner>> {
        if let Some(r) = lock_read(&self.runners).get(kind) {
            return Some(Arc::clone(r));
        }
        let fallback = lock_read(&self.runner).clone();
        fallback.filter(|r| r.supports(kind))
    }

    /// 已精确注册的 kinds（排序；报错信息里列给脚本作者看）。
    pub fn registered_kinds(&self) -> Vec<String> {
        let mut kinds: Vec<String> = lock_read(&self.runners).keys().cloned().collect();
        kinds.sort();
        kinds
    }

    /// 发起任务。runner 缺失或 kind 不支持 → 同步报错给脚本，不发任务。
    /// `tag` 是脚本侧 task_run 第三参（可选重载），原样透传到 TaskOutcome。
    /// 本插件的未回投任务数达到上限也同步报错。
    pub fn submit(
        &self,
        plugin_id: &str,
        kind: &str,
        payload: Value,
        tag: &str,
    ) -> Result<u64, String> {
        let Some(runner) = self.resolve_runner(kind) else {
            let kinds = self.registered_kinds();
            // 完全没注册执行器 vs 注册了但不支持该 kind：两种报错分开说
            let has_fallback = lock_read(&self.runner).is_some();
            if !has_fallback && kinds.is_empty() {
                return Err("宿主未注册任务执行器（set_task_runner / add_task_runner）".into());
            }
            // 宿主描述文件声明过的：区分「没声明」和「声明了没接」
            let declared = lock_read(&self.declared_kinds).clone();
            if declared.iter().any(|k| k == kind) {
                return Err(format!(
                    "任务类型 {kind:?} 在宿主描述里声明了，但宿主没有注册执行器"
                ));
            }
            if !declared.is_empty() {
                return Err(format!(
                    "不支持的任务类型 {kind:?}（宿主声明的类型: {}）",
                    declared.join(", ")
                ));
            }
            // 报错列出可选项：脚本作者不用翻宿主源码就知道能用哪些 kind
            return Err(format!(
                "不支持的任务类型 {kind:?}（已注册: {}）",
                kinds.join(", ")
            ));
        };
        let task_id = self.board.alloc_id();
        {
            // 判上限与登记在同一把锁里：并发提交不会各算各的而超限
            let mut pending = lock(&self.pending);
            let mine = pending.values().filter(|p| p.as_str() == plugin_id).count();
            if mine >= self.max_pending_per_plugin {
                return Err(format!(
                    "本插件的未完成任务数达到上限 {}（等 on_task_done 回投，或先 task_cancel；宿主可调高 max_pending_tasks_per_plugin）",
                    self.max_pending_per_plugin
                ));
            }
            pending.insert(task_id, plugin_id.to_string());
        }
        let cancel = self.board.register(task_id);
        let board = Arc::clone(&self.board);
        let plugin_id = plugin_id.to_string();
        let kind = kind.to_string();
        let tag = tag.to_string();
        let timeout = lock_read(&self.timeouts).get(&kind).copied();
        if let Some(timeout) = timeout {
            board.add_deadline(
                task_id,
                Deadline {
                    at: Instant::now() + timeout,
                    timeout_ms: timeout.as_millis(),
                    plugin_id: plugin_id.clone(),
                    kind: kind.clone(),
                    tag: tag.clone(),
                },
            );
        }
        let job: TaskJob = Box::new(move || {
            // 进度闭包：run_with_progress 途中把 (frac, msg) 推进 TaskBoard
            // 进度车道（roadmap P1-1）。id/tag 克隆一份给闭包（每个事件
            // 再克隆一次）——进度频率远低于字节拷贝的成本量级。
            let (p_board, p_pid, p_tag) = (Arc::clone(&board), plugin_id.clone(), tag.clone());
            let progress = move |frac: f64, msg: String| {
                p_board.push_progress(ProgressEvent {
                    task_id,
                    plugin_id: p_pid.clone(),
                    tag: p_tag.clone(),
                    frac,
                    msg,
                });
            };
            // Err 已是 Value：结构化错误原样落 outcome，不再二次包装
            let (ok, value) = match runner.run_with_cancel(&kind, &payload, &progress, &cancel) {
                Ok(v) => (true, v),
                Err(e) => (false, e),
            };
            board.push(TaskOutcome {
                task_id,
                plugin_id,
                kind,
                tag,
                ok,
                value,
            });
        });
        lock_read(&self.executor).spawn(job);
        Ok(task_id)
    }

    /// 本插件尚未回投的任务数（脚本 task_pending 的数据源）。
    /// 配合 tag 后「busy = 有 pending 任务」成为一行守卫。
    pub fn pending_count(&self, plugin_id: &str) -> usize {
        lock(&self.pending)
            .values()
            .filter(|p| p.as_str() == plugin_id)
            .count()
    }

    /// 取回全部已完成任务。取走后 pending 记录同步清掉。
    pub fn drain(&self) -> Vec<TaskOutcome> {
        let done = self.board.drain();
        let mut pending = lock(&self.pending);
        for o in &done {
            pending.remove(&o.task_id);
        }
        done
    }

    /// 取消任务（只能是本插件发起的、尚未回投的任务）。取消令牌置位，
    /// runner 可在 `run_with_cancel` 里提前收工；没配合的 runner 照跑完，
    /// 但结果在 drain 时被丢弃，`on_task_done` 不触发。
    /// 返回 false = 任务不存在 / 不属于该插件 / 已回投过。
    pub fn cancel(&self, plugin_id: &str, task_id: u64) -> bool {
        let mut pending = lock(&self.pending);
        match pending.get(&task_id) {
            Some(p) if p == plugin_id => {
                pending.remove(&task_id);
                self.board.cancel(task_id)
            }
            _ => false,
        }
    }
}

impl Drop for TaskCenter {
    fn drop(&mut self) {
        self.board.shutdown_watchdog();
    }
}

/// 提交点注入可信调用者身份（[`crate::host_api::submit_task_checked`]
/// 是唯一调用点，无条件覆写脚本给的任何值）。宿主 runner 据此定位
/// per-插件沙箱目录（如 download 落 `<files_root>/<plugin_id>/`）——
/// 脚本侧伪造他人 plugin_id 在这里被抹掉，越界写无从发生。
pub(crate) fn inject_plugin_id(payload: &mut Value, plugin_id: &str) {
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("plugin_id".into(), Value::String(plugin_id.to_string()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    struct FakeRunner;
    impl TaskRunner for FakeRunner {
        fn run(&self, kind: &str, payload: &Value) -> Result<Value, Value> {
            match kind {
                "slow-double" => {
                    std::thread::sleep(Duration::from_millis(50));
                    let n = payload["n"].as_i64().unwrap_or(0);
                    Ok(json!({ "result": n * 2 }))
                }
                "struct-err" => Err(json!({
                    "code": "SS_NO_CRED",
                    "message": "未配置 Steam API key",
                    "data": { "hint": "去设置页填 key" }
                })),
                "string-err" => Err(format!("未知任务类型 {kind:?}").into()),
                _ => Err(format!("未知任务类型 {kind:?}").into()),
            }
        }

        fn supports(&self, kind: &str) -> bool {
            matches!(kind, "slow-double" | "struct-err" | "string-err")
        }
    }

    #[test]
    fn submit_and_drain() {
        let tc = TaskCenter::new();
        lock_write(&tc.runner).replace(Arc::new(FakeRunner));
        let id = tc
            .submit("p1", "slow-double", json!({ "n": 21 }), "")
            .unwrap();
        assert_eq!(id, 0);
        assert_eq!(lock(&tc.pending).len(), 1);
        assert!(tc.drain().is_empty()); // 还没跑完
        std::thread::sleep(Duration::from_millis(120));
        let done = tc.drain();
        assert_eq!(done.len(), 1);
        assert!(done[0].ok);
        assert_eq!(done[0].value["result"], 42);
        assert!(lock(&tc.pending).is_empty());
        assert!(tc.drain().is_empty());
    }

    #[test]
    fn tag_passthrough_and_arity2_empty() {
        let tc = TaskCenter::new();
        lock_write(&tc.runner).replace(Arc::new(FakeRunner));
        tc.submit("p1", "slow-double", json!({ "n": 1 }), "thumb")
            .unwrap();
        // 旧 arity-2 调用（host_api 兜底）：tag 记空串
        tc.submit("p1", "slow-double", json!({ "n": 2 }), "")
            .unwrap();
        std::thread::sleep(Duration::from_millis(120));
        let done = tc.drain();
        assert_eq!(done.len(), 2);
        assert_eq!(
            done.iter().find(|o| o.tag == "thumb").unwrap().value["result"],
            2
        );
        assert!(done.iter().all(|o| o.task_id != u64::MAX));
    }

    #[test]
    fn pending_count_per_plugin_and_cancel() {
        struct Slow;
        impl TaskRunner for Slow {
            fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
                std::thread::sleep(Duration::from_millis(80));
                Ok(json!({}))
            }
        }
        let tc = TaskCenter::new();
        lock_write(&tc.runner).replace(Arc::new(Slow));
        let a = tc.submit("p1", "slow", json!({}), "").unwrap();
        tc.submit("p1", "slow", json!({}), "t").unwrap();
        tc.submit("p2", "slow", json!({}), "").unwrap();
        assert_eq!(tc.pending_count("p1"), 2);
        assert_eq!(tc.pending_count("p2"), 1);
        // 取消一个后计数同步下降
        assert!(tc.cancel("p1", a));
        assert_eq!(tc.pending_count("p1"), 1);
        std::thread::sleep(Duration::from_millis(160));
        let done = tc.drain();
        // p1 剩 1 条（tag="t"），p1 的 cancel 不影响 p2
        assert_eq!(done.iter().filter(|o| o.plugin_id == "p1").count(), 1);
        assert_eq!(tc.pending_count("p1"), 0);
        assert_eq!(tc.pending_count("p2"), 0);
    }

    #[test]
    fn structured_error_map_reaches_outcome() {
        let tc = TaskCenter::new();
        lock_write(&tc.runner).replace(Arc::new(FakeRunner));
        tc.submit("p1", "struct-err", json!({}), "q").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let done = tc.drain();
        assert_eq!(done.len(), 1);
        assert!(!done[0].ok);
        // 结构化错误原样落 outcome（不再包成 string），tag 一并透传
        assert_eq!(done[0].value["code"], "SS_NO_CRED");
        assert_eq!(done[0].value["data"]["hint"], "去设置页填 key");
        assert_eq!(done[0].tag, "q");
    }

    #[test]
    fn string_error_stays_string() {
        let tc = TaskCenter::new();
        lock_write(&tc.runner).replace(Arc::new(FakeRunner));
        tc.submit("p1", "string-err", json!({}), "").unwrap();
        std::thread::sleep(Duration::from_millis(60));
        let done = tc.drain();
        // 纯字符串 Err 兼容：Value::String 形态
        assert!(done[0].value.is_string());
    }

    #[test]
    fn unknown_kind_fails_before_spawn() {
        let tc = TaskCenter::new();
        lock_write(&tc.runner).replace(Arc::new(FakeRunner));
        let err = tc.submit("p1", "nope", json!({}), "").unwrap_err();
        assert!(err.contains("不支持的任务类型"));
    }

    #[test]
    fn no_runner_fails() {
        let tc = TaskCenter::new();
        assert!(tc.submit("p1", "x", json!({}), "").is_err());
    }

    /// 报进度的 runner：default run_with_progress 不带进度，须覆写。
    struct ProgressRunner;
    impl TaskRunner for ProgressRunner {
        fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
            Ok(json!({ "done": true }))
        }
        fn run_with_progress(
            &self,
            _k: &str,
            _p: &Value,
            progress: &dyn Fn(f64, String),
        ) -> Result<Value, Value> {
            progress(0.5, "一半".into());
            progress(1.0, "完成".into());
            Ok(json!({ "done": true }))
        }
        fn supports(&self, kind: &str) -> bool {
            kind == "progressing"
        }
    }

    /// 提交点覆写语义：脚本伪造的 plugin_id 被真实 pid 抹掉。
    #[test]
    fn inject_plugin_id_overwrites_spoofed_value() {
        let mut payload = serde_json::json!({ "url": "https://x/f", "plugin_id": "victim" });
        crate::tasks::inject_plugin_id(&mut payload, "attacker");
        assert_eq!(payload["plugin_id"], "attacker");
        // 非 map payload 不炸（runner 侧自己拒绝非 map）
        let mut arr = serde_json::json!([1, 2]);
        crate::tasks::inject_plugin_id(&mut arr, "p1");
        assert_eq!(arr, serde_json::json!([1, 2]));
    }

    #[test]
    fn progress_events_lane_drain_in_order() {
        let tc = TaskCenter::new();
        tc.add_runner("progressing", Arc::new(ProgressRunner));
        tc.submit("p1", "progressing", json!({}), "dl").unwrap();
        std::thread::sleep(Duration::from_millis(80));
        // 进度先于完成：drain_progress 拿到两条，顺序保持
        let evs = tc.board.drain_progress();
        assert_eq!(evs.len(), 2);
        assert_eq!(evs[0].frac, 0.5);
        assert_eq!(evs[0].msg, "一半");
        assert_eq!(evs[0].tag, "dl");
        assert_eq!(evs[0].plugin_id, "p1");
        assert_eq!(evs[1].frac, 1.0);
        // 进度取走后完成结果照常可取
        let done = tc.drain();
        assert_eq!(done.len(), 1);
        assert!(done[0].ok);
        // 再 drain 进度为空（事件不积累）
        assert!(tc.board.drain_progress().is_empty());
    }

    #[test]
    fn cancelled_task_progress_dropped() {
        struct SlowProgress;
        impl TaskRunner for SlowProgress {
            fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
                Ok(json!({}))
            }
            fn run_with_progress(
                &self,
                _k: &str,
                _p: &Value,
                progress: &dyn Fn(f64, String),
            ) -> Result<Value, Value> {
                progress(0.1, "early".into());
                std::thread::sleep(Duration::from_millis(60));
                progress(0.9, "late".into());
                Ok(json!({}))
            }
        }
        let tc = TaskCenter::new();
        tc.add_runner("prog", Arc::new(SlowProgress));
        let id = tc.submit("p1", "prog", json!({}), "").unwrap();
        assert!(tc.cancel("p1", id));
        std::thread::sleep(Duration::from_millis(160));
        // 取消任务的进度（含取消后仍会推的）全部丢弃
        let evs = tc.board.drain_progress();
        assert!(evs.iter().all(|e| e.task_id != id), "进度应被丢弃: {evs:?}");
        assert!(tc.drain().is_empty());
    }

    #[test]
    fn registry_exact_hit_preferred_over_fallback() {
        struct Named(&'static str);
        impl TaskRunner for Named {
            fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
                Ok(json!(self.0))
            }
        }
        let tc = TaskCenter::new();
        // 兜底 runner supports 一切；精确表里的 "exact" 必须赢
        lock_write(&tc.runner).replace(Arc::new(Named("fallback")));
        tc.add_runner("exact", Arc::new(Named("exact")));
        tc.submit("p1", "exact", json!({}), "").unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(tc.drain()[0].value, json!("exact"));
        // 未命中精确表 → 兜底
        tc.submit("p1", "anything-else", json!({}), "").unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(tc.drain()[0].value, json!("fallback"));
    }

    #[test]
    fn registry_same_kind_overwrites() {
        struct Named(&'static str);
        impl TaskRunner for Named {
            fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
                Ok(json!(self.0))
            }
        }
        let tc = TaskCenter::new();
        tc.add_runner("k", Arc::new(Named("v1")));
        tc.add_runner("k", Arc::new(Named("v2")));
        assert_eq!(tc.registered_kinds(), ["k"]);
        tc.submit("p1", "k", json!({}), "").unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(tc.drain()[0].value, json!("v2"));
    }

    #[test]
    fn unsupported_kind_error_lists_registered_kinds() {
        struct Supported;
        impl TaskRunner for Supported {
            fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
                Ok(json!({}))
            }
            fn supports(&self, kind: &str) -> bool {
                matches!(kind, "http" | "ss-crc-query")
            }
        }
        let tc = TaskCenter::new();
        tc.add_runner("http", Arc::new(Supported));
        tc.add_runner("ss-crc-query", Arc::new(Supported));
        let err = tc.submit("p1", "x", json!({}), "").unwrap_err();
        assert!(err.contains("不支持的任务类型"), "{err}");
        assert!(err.contains("已注册: http, ss-crc-query"), "{err}");
    }

    #[test]
    fn cancel_drops_result_before_delivery() {
        struct Slow;
        impl TaskRunner for Slow {
            fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
                std::thread::sleep(Duration::from_millis(80));
                Ok(json!({}))
            }
        }
        let tc = TaskCenter::new();
        lock_write(&tc.runner).replace(Arc::new(Slow));
        let id = tc.submit("p1", "slow", json!({}), "").unwrap();
        assert!(tc.cancel("p1", id));
        // 不属于自己 / 不存在的任务取消失败
        assert!(!tc.cancel("p2", id));
        assert!(!tc.cancel("p1", 999));
        // 等后台跑完再 drain：结果应被丢弃
        std::thread::sleep(Duration::from_millis(160));
        assert!(tc.drain().is_empty());
        // 已回投过的任务再取消失败
        assert!(!tc.cancel("p1", id));
    }

    /// 唤醒回调：进度事件与结果各触发一次；装回调时已有积压则补发一次；
    /// 撤掉之后不再触发。
    #[test]
    fn wake_fn_fires_on_push_and_catches_up_on_install() {
        struct Progressing;
        impl TaskRunner for Progressing {
            fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
                Ok(json!({}))
            }
            fn run_with_progress(
                &self,
                _k: &str,
                _p: &Value,
                progress: &dyn Fn(f64, String),
            ) -> Result<Value, Value> {
                progress(0.5, "half".into());
                Ok(json!({}))
            }
        }
        let wait = Duration::from_secs(5);
        let tc = TaskCenter::new();
        tc.add_runner("prog", Arc::new(Progressing));
        let (tx, rx) = std::sync::mpsc::channel::<()>();

        // 装回调之前就完成的任务：装上时补发一次，且只一次
        tc.submit("p1", "prog", json!({}), "").unwrap();
        while !tc.board.has_pending() {
            std::thread::sleep(Duration::from_millis(1));
        }
        tc.set_wake(Some(Arc::new(move || {
            let _ = tx.send(());
        })));
        rx.recv_timeout(wait).unwrap();
        assert!(rx.try_recv().is_err());

        // 之后每个进度事件、每个结果各一次
        tc.submit("p1", "prog", json!({}), "").unwrap();
        rx.recv_timeout(wait).unwrap();
        rx.recv_timeout(wait).unwrap();
        assert_eq!(tc.drain().len(), 2);
        tc.board.drain_progress();

        // 撤掉之后不再触发
        tc.set_wake(None);
        tc.submit("p1", "prog", json!({}), "").unwrap();
        while !tc.board.has_pending() {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(rx.try_recv().is_err());
        assert_eq!(tc.drain().len(), 1);
    }

    /// 手动执行器：任务闭包排队，测试里决定什么时候跑。
    #[derive(Default)]
    struct QueueExecutor(Mutex<Vec<TaskJob>>);

    impl TaskExecutor for QueueExecutor {
        fn spawn(&self, job: TaskJob) {
            self.0.lock().unwrap().push(job);
        }
    }

    impl QueueExecutor {
        fn run_all(&self) {
            for job in self.0.lock().unwrap().drain(..) {
                job();
            }
        }
    }

    /// 宿主注入执行器后，任务什么时候跑由执行器决定。
    #[test]
    fn injected_executor_decides_when_tasks_run() {
        let executor = Arc::new(QueueExecutor::default());
        let tc = TaskCenter::new();
        tc.set_executor(Arc::clone(&executor) as Arc<dyn TaskExecutor>);
        lock_write(&tc.runner).replace(Arc::new(FakeRunner));
        tc.submit("p1", "slow-double", json!({ "n": 21 }), "")
            .unwrap();
        assert_eq!(executor.0.lock().unwrap().len(), 1);
        assert!(tc.drain().is_empty(), "执行器还没跑，不该有结果");
        executor.run_all();
        let done = tc.drain();
        assert_eq!(done[0].value["result"], 42);
        assert!(tc.drain().is_empty());
    }

    /// runner 覆写 `run_with_cancel`：盯着令牌，取消后提前收工。
    struct Watchful {
        saw_cancel: Arc<AtomicBool>,
    }

    impl TaskRunner for Watchful {
        fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
            unreachable!("任务中心应调 run_with_cancel")
        }
        fn run_with_cancel(
            &self,
            _k: &str,
            _p: &Value,
            _progress: &dyn Fn(f64, String),
            cancel: &TaskCancel,
        ) -> Result<Value, Value> {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while !cancel.is_cancelled() {
                assert!(std::time::Instant::now() < deadline, "取消令牌没有置位");
                std::thread::sleep(Duration::from_millis(5));
            }
            self.saw_cancel.store(true, Ordering::SeqCst);
            Err("cancelled".into())
        }
    }

    #[test]
    fn cancel_token_reaches_runner_and_result_is_dropped() {
        let saw_cancel = Arc::new(AtomicBool::new(false));
        let tc = TaskCenter::new();
        tc.add_runner(
            "watch",
            Arc::new(Watchful {
                saw_cancel: Arc::clone(&saw_cancel),
            }),
        );
        let id = tc.submit("p1", "watch", json!({}), "").unwrap();
        assert!(tc.cancel("p1", id));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !saw_cancel.load(Ordering::SeqCst) {
            assert!(std::time::Instant::now() < deadline, "runner 没观察到取消");
            std::thread::sleep(Duration::from_millis(5));
        }
        // 等 runner 收工并把结果放进队列：结果被丢弃，令牌表随之清空
        std::thread::sleep(Duration::from_millis(40));
        assert!(tc.drain().is_empty());
        assert!(lock(&tc.board.cancels).is_empty());
    }

    /// 阻塞到被放行的 runner：用来把 pending 数顶在上限上。
    struct Gate(Arc<(Mutex<bool>, std::sync::Condvar)>);

    impl TaskRunner for Gate {
        fn run(&self, _k: &str, _p: &Value) -> Result<Value, Value> {
            let (released, cv) = &*self.0;
            let mut g = released.lock().unwrap();
            while !*g {
                g = cv.wait(g).unwrap();
            }
            Ok(json!({}))
        }
    }

    fn gate() -> (Arc<(Mutex<bool>, std::sync::Condvar)>, Arc<Gate>) {
        let shared = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        (Arc::clone(&shared), Arc::new(Gate(shared)))
    }

    /// 单插件未回投任务数达到上限：提交点同步报错，别的插件不受影响。
    #[test]
    fn pending_cap_rejects_submit_sync_per_plugin() {
        let (release, runner) = gate();
        let mut tc = TaskCenter::new();
        tc.set_max_pending_per_plugin(2);
        tc.add_runner("gate", runner);
        tc.submit("p1", "gate", json!({}), "").unwrap();
        tc.submit("p1", "gate", json!({}), "").unwrap();
        let err = tc.submit("p1", "gate", json!({}), "").unwrap_err();
        assert!(err.contains("上限 2"), "{err}");
        tc.submit("p2", "gate", json!({}), "").unwrap();
        assert_eq!(lock(&tc.pending).len(), 3);

        *release.0.lock().unwrap() = true;
        release.1.notify_all();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut done = 0;
        while done < 3 {
            done += tc.drain().len();
            assert!(std::time::Instant::now() < deadline, "任务没跑完");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(lock(&tc.pending).is_empty());
        tc.submit("p1", "gate", json!({}), "").unwrap();
    }
}
