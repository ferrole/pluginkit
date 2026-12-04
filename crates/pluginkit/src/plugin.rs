//! 已加载插件的执行态：独立 Engine + 缓存 AST + 持久 Scope + 运行错误环，
//! 外加宿主/引擎共享的句柄 `HostHandles`。二者都线程安全：`PluginHost`
//! 可跨线程共享，插件间并行、插件内串行（见 `host.rs`）。

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

use rhai::{Dynamic, Engine};

use crate::error::{PluginError, TIMEOUT_MARKER};
use crate::json::{dynamic_to_json, json_to_dynamic};
use crate::manifest::PluginManifest;
use crate::policy::SandboxPolicy;
use crate::registry::Registry;

/// 插件命名空间下的宿主侧存储（serde_json 落盘由嵌入方负责）。
/// 类型本体与后端实现在 [`crate::storage`]；此处 re-export 维持既有
/// 公开路径不变（嵌入方 `pluginkit::plugin::StorageMap` 照常可用）。
pub use crate::storage::StorageMap;

/// 插件日志环：总量封顶，满了淘汰持有条目最多的插件的最早一条。只留一个
/// 插件时淘汰的就是全局最早的一条，与普通环形缓冲相同；话多的插件占满
/// 环之后，别的插件每写一条只挤掉它的一条，安静插件的日志留得住。
#[derive(Debug, Default)]
pub(crate) struct LogRing {
    pub(crate) entries: VecDeque<LogEntry>,
    per_plugin: HashMap<String, usize>,
}

impl LogRing {
    fn push(&mut self, entry: LogEntry, cap: usize) {
        if cap == 0 {
            return;
        }
        while self.entries.len() >= cap {
            let greediest = self
                .per_plugin
                .iter()
                .max_by_key(|(_, count)| **count)
                .map(|(plugin_id, _)| plugin_id.clone());
            let Some(greediest) = greediest else {
                break;
            };
            let Some(pos) = self.entries.iter().position(|e| e.plugin_id == greediest) else {
                break;
            };
            self.remove(pos);
        }
        *self.per_plugin.entry(entry.plugin_id.clone()).or_default() += 1;
        self.entries.push_back(entry);
    }

    fn remove(&mut self, pos: usize) {
        if let Some(removed) = self.entries.remove(pos)
            && let Some(count) = self.per_plugin.get_mut(&removed.plugin_id)
        {
            *count -= 1;
            if *count == 0 {
                self.per_plugin.remove(&removed.plugin_id);
            }
        }
    }
}

/// 取锁助手（忽略中毒）：脚本或宿主函数 panic 不该让一把锁从此每次取用
/// 都连锁 panic——单线程时代 `RefCell` 没有这种永久损伤，换锁后保持同等韧性。
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// [`lock`] 的读写锁版本（读侧）。
pub(crate) fn lock_read<T>(m: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    m.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// [`lock`] 的读写锁版本（写侧）。
pub(crate) fn lock_write<T>(m: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    m.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogLevel {
    Info,
    Warn,
    Error,
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub ts_ms: i64,
    pub plugin_id: String,
    pub level: LogLevel,
    pub message: String,
    /// 结构化字段（roadmap §4.6 log_kv）：object map；None = 旧式纯文本
    /// 日志。Option 而非空 map 是为了消费方（日志面板/落盘）零成本区分
    /// 「没有 kv」与「空 kv」，旧条目/旧插件完全兼容。
    pub kv: Option<serde_json::Value>,
}

/// toast 动作按钮（roadmap §4.6 ui_toast_actions）：`id` 是脚本语义的
/// 机器标识（点击时原样回投 toast_action hook），`label` 是用户可见文案。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToastAction {
    pub label: String,
    pub id: String,
}

/// 墙钟时间片：宿主每次调用前置 deadline（epoch 毫秒），on_progress 读取并
/// 中止超时调用。on_progress 回调要求 SendSync，故用 Arc + 原子量，
/// 且每 32 次操作才查一次墙钟（避免每个操作一次 syscall）。
pub(crate) struct EngineTimer {
    /// 0 = 未设防；否则为超时时刻的 epoch 毫秒。
    deadline_ms: std::sync::atomic::AtomicI64,
    tick: std::sync::atomic::AtomicU64,
}

impl EngineTimer {
    pub fn new() -> Self {
        Self {
            deadline_ms: std::sync::atomic::AtomicI64::new(0),
            tick: std::sync::atomic::AtomicU64::new(0),
        }
    }

    #[inline]
    pub fn arm(&self, timeout: Option<Duration>) {
        let deadline = timeout
            .map(|t| now_ms() + t.as_millis() as i64)
            .unwrap_or(0);
        self.deadline_ms
            .store(deadline, std::sync::atomic::Ordering::Relaxed);
    }

    /// 每 32 次操作检查一次墙钟，超时返回中止标记。
    #[inline]
    pub(crate) fn progress_check(&self) -> Option<Dynamic> {
        use std::sync::atomic::Ordering;
        let n = self.tick.fetch_add(1, Ordering::Relaxed);
        if n & 0x1F != 0 {
            return None;
        }
        let deadline = self.deadline_ms.load(Ordering::Relaxed);
        if deadline != 0 && now_ms() >= deadline {
            Some(Dynamic::from(TIMEOUT_MARKER))
        } else {
            None
        }
    }
}

/// 引擎/闭包共享的宿主句柄。
/// 插件主动请求 UI 动作的回调桥（脚本 `ui_open_modal` → 宿主实现）。
/// 实现必须线程安全：脚本同步调用内联执行，哪个线程调插件，回调就落在
/// 哪个线程上。
pub trait UiDelegate: Send + Sync {
    /// 插件请求打开自己声明的 modal。
    fn open_modal(&self, plugin_id: &str, modal_id: &str);
    /// 插件请求弹 toast（level: "ok" | "warn" | "error" | "info"）。
    fn toast(&self, plugin_id: &str, level: &str, message: &str);
    /// 带动作按钮的 toast（roadmap §4.6）：宿主渲染按钮，用户点击后经
    /// `toast_action` hook 回投 `{plugin_id, id, label}`。这是定向事件，宿主
    /// 用 `PluginHost::call_hook_to(plugin_id, "toast_action", …)` 投递。
    /// default 空实现 =
    /// 宿主不区分普通/动作 toast（按钮静默丢弃）——与 refresh 同哲学，
    /// 宿主无感升级。
    fn toast_actions(
        &self,
        _plugin_id: &str,
        _level: &str,
        _message: &str,
        _actions: &[ToastAction],
    ) {
    }
    /// 插件请求关闭自己的 modal（任务完成后的自动收尾）。
    fn close_modal(&self, plugin_id: &str, modal_id: &str);
    /// 插件请求打开自己声明的平铺页面（Page；宿主无页面概念时可忽略）。
    fn open_page(&self, _plugin_id: &str, _page_id: &str) {}
    /// 插件请求关闭自己声明的平铺页面。
    fn close_page(&self, _plugin_id: &str, _page_id: &str) {}
    /// 插件主动请求重渲染（脚本 `ui_refresh`，roadmap §2.2 P0-3）：
    /// 宿主重新调用该插件全部 render/open_fn。default 空实现 = 宿主无感，
    /// 不实现时脚本调用为 no-op（与权限 gating 的「没人消费宁可不存在」
    /// 不同——函数存在但由宿主决定语义）。
    fn refresh(&self, _plugin_id: &str) {}
}

/// 宿主各张共享表（注册表/存储/日志/任务/处理器…）。`Arc` 共享给全部
/// 插件引擎的宿主函数闭包；每张表自带锁，任何脚本都不在持表锁时运行。
pub(crate) struct HostHandles {
    pub registry: Arc<RwLock<Registry>>,
    /// 存储后端：默认 MemoryStore（内存表 + 宿主自己落盘），可换 RedbStore
    /// （写即提交）。Box<dyn> 让 restore_storage 能整体换掉后端实例。
    pub storage: crate::storage::SharedStorage,
    pub logs: Arc<Mutex<LogRing>>,
    pub log_cap: usize,
    pub tasks: Arc<crate::tasks::TaskCenter>,
    pub handlers: crate::handlers::SharedHandlerTable,
    pub ui: RwLock<Option<std::sync::Arc<dyn UiDelegate>>>,
    /// 宿主已知 hook 事件：事件名 → 投递范围（register_hook 时未知事件给出
    /// 警告；定向事件拒绝 `call_hook` 广播）。
    pub known_events: RwLock<BTreeMap<String, HookScope>>,
    /// 订阅某个事件所需的权限（事件名 → 权限），宿主经
    /// `PluginHost::set_hook_permission` 或描述文件 `[[hook_events]] permission`
    /// 登记；没登记的事件任何持有 `hooks` 权限的插件都能订阅。
    pub hook_permissions: RwLock<HashMap<String, String>>,
    /// files 能力域的沙箱根目录（roadmap §2.4）。None = 未配置，
    /// 文件函数一律不注册（「没人消费宁可不存在」）。须在加载插件
    /// 前设置——引擎构建期按此条件注册。
    pub files_root: RwLock<Option<PathBuf>>,
    /// file_copy 导出通道的宿主处理器。None = 导出函数不注册；
    /// 目标合法性完全由宿主负责（见 crate::files::FileExportFn）。
    pub file_export: RwLock<Option<crate::files::FileExportFn>>,
    /// 宿主额外放行的图片目录（`PluginHost::set_image_roots`）：描述树的
    /// `image` 节点除了插件自己的文件沙箱，只能引用这些目录里的文件。
    pub image_roots: RwLock<Vec<PathBuf>>,
    /// 已放行的图片（插件 id, 脚本给的路径）→ 规范化路径。解析要 realpath，
    /// 封面墙一帧几百张，逐帧重解析太贵；宿主改沙箱或放行目录时清空。
    pub image_cache: RwLock<HashMap<(String, String), PathBuf>>,
    /// 宿主引擎钩子（按注册顺序；见 [`crate::host_api::EngineHook`]）。
    pub engine_hooks: RwLock<Vec<crate::host_api::EngineHook>>,
    /// 宿主登记的权限（内置表之外的补充，见 [`crate::capabilities::HostPermissions`]）。
    pub host_permissions: RwLock<crate::capabilities::HostPermissions>,
    /// 宿主登记的扩展点种类：种类名 → 声明（权限、opts schema）
    /// （`PluginHost::register_extension_kind_with`）。
    pub extension_kinds: RwLock<HashMap<String, crate::registry::ExtensionKind>>,
    /// 各插件的授权集：插件 id → 用户批准的权限。没登记 = 清单申请的
    /// 全部授予；登记了就按「申请 ∩ 授权」构建引擎
    /// （`PluginHost::set_plugin_grants`）。
    pub grants: RwLock<HashMap<String, std::collections::HashSet<String>>>,
    /// 宿主安装过的描述文件（`PluginHost::install_host_descriptor`）。
    pub descriptor: RwLock<Option<Arc<crate::HostDescriptor>>>,
    /// 宿主认领的清单段名（`HostDescriptor::install`）：装载、安装、验签
    /// 解析 `plugin.kdl` 时按它放行顶层节点。
    pub manifest_sections: RwLock<Vec<String>>,
    /// 熔断策略（`PluginHost::set_breaker_policy`）。调用前先克隆 Arc 再
    /// 放锁：策略是宿主代码，不持锁跑。
    pub breaker_policy: RwLock<Arc<dyn crate::policy::BreakerPolicy>>,
    /// 密钥配置项（`type = "secret"`）的保管后端（`PluginHost::set_secret_store`）。
    pub secret_store: crate::config::SharedSecretStore,
    /// 各插件入口脚本定义的顶层函数名（插件 id → 名字表）。登记类宿主
    /// 函数据此校验 handler 是否存在；表在编译之后、跑顶层之前填好。
    pub script_fns: RwLock<HashMap<String, Arc<RwLock<HashSet<String>>>>>,
}

/// hook 事件的投递范围。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HookScope {
    /// 广播：`call_hook` 发给全部订阅者。宿主生命周期事件属于这一类。
    #[default]
    Broadcast,
    /// 定向：事件只属于一个插件（`ui_event`、`modal_closed`、`toast_action`、
    /// `config_changed`）。须经 [`crate::PluginHost::call_hook_to`] 指明归属
    /// 插件，`call_hook` 对它拒绝投递。
    Addressed,
}

/// pluginkit 自带语义的 hook 事件及其投递范围（`pluginkit-build check` 用）。
pub fn builtin_hook_events() -> impl Iterator<Item = (&'static str, HookScope)> {
    DEFAULT_HOOK_EVENTS.iter().copied()
}

/// pluginkit 自带语义的 hook 事件及其投递范围，任何宿主都用得上。宿主
/// 自己的事件（经 `PluginHost::declare_hook_event` 或描述文件的
/// `[[hook_events]]` 登记）不在这里：某个领域的事件名对别的宿主没有意义。
/// 宿主生命周期事件是广播；只属于一个插件的事件是定向——投给全部插件
/// 等于让别的插件读到它的界面数据和配置改动。
const DEFAULT_HOOK_EVENTS: &[(&str, HookScope)] = &[
    ("startup", HookScope::Broadcast),
    ("ui_event", HookScope::Addressed),
    ("modal_closed", HookScope::Addressed),
    ("toast_action", HookScope::Addressed),
    // 配置改动（宿主设置界面写入后回投；payload 带 plugin/key/value）
    ("config_changed", HookScope::Addressed),
];

pub(crate) fn default_known_events() -> BTreeMap<String, HookScope> {
    DEFAULT_HOOK_EVENTS
        .iter()
        .map(|(name, scope)| (name.to_string(), *scope))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginState {
    Active,
    /// 被禁用（手动禁用或熔断），`reason` 说明来源。
    Disabled {
        reason: String,
    },
}

/// 一个插件函数的调用统计（[`crate::PluginHost::call_stats`]）。时长是
/// 脚本执行的墙钟时间，不含排队等执行锁的时间。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CallStats {
    /// 执行过脚本的调用次数。
    pub calls: u64,
    /// 其中出错的次数（调用返回了任何 [`PluginError`]）。
    pub errors: u64,
    /// 其中计入熔断的运行错误（[`PluginError::is_runtime_failure`]）次数。
    pub failures: u64,
    /// 累计执行时间。
    pub total_time: Duration,
    /// 单次最长执行时间。
    pub max_time: Duration,
    /// 累计排队时间：调用开始前等该插件执行锁的时间（同插件的调用串行，
    /// 前一个调用没跑完，后面的就排在它后面）。
    pub queue_time: Duration,
}

impl CallStats {
    /// 平均执行时间；没调用过返回 None。
    pub fn avg_time(&self) -> Option<Duration> {
        (self.calls != 0)
            .then(|| Duration::from_nanos((self.total_time.as_nanos() / self.calls as u128) as u64))
    }
}

/// 插件的调用统计，按函数名分组：宿主调用的函数，加上跑过的生命周期
/// 钩子（`plugin_init` 等）。带归属的调用（命令、界面、hook 事件）另外按
/// 归属记在 [`Self::sites`]。
#[derive(Debug, Clone, Default)]
pub struct PluginStats {
    pub functions: BTreeMap<String, CallStats>,
    /// 按扩展点分组的统计，键是调用时给的归属（如 `命令 "save"`、界面 id）。
    pub sites: BTreeMap<String, CallStats>,
}

impl PluginStats {
    /// 各函数的合计。
    pub fn total(&self) -> CallStats {
        self.functions
            .values()
            .fold(CallStats::default(), |mut sum, s| {
                sum.calls += s.calls;
                sum.errors += s.errors;
                sum.failures += s.failures;
                sum.total_time += s.total_time;
                sum.max_time = sum.max_time.max(s.max_time);
                sum.queue_time += s.queue_time;
                sum
            })
    }
}

/// 调用统计表。锁是叶子：持有它时不取别的锁，所以查询不排在一次进行中
/// 的脚本调用后面（执行锁 → 统计表，单向）。
#[derive(Default)]
pub(crate) struct StatsTable {
    functions: Mutex<BTreeMap<String, CallStats>>,
    /// 按扩展点（命令、界面、hook 事件）分组的统计：一个函数被多个界面
    /// 共用时，按函数看不出来是哪个界面在慢或在出错。
    sites: Mutex<BTreeMap<String, CallStats>>,
}

impl StatsTable {
    pub(crate) fn snapshot(&self) -> PluginStats {
        PluginStats {
            functions: lock(&self.functions).clone(),
            sites: lock(&self.sites).clone(),
        }
    }

    /// 一次执行完的调用排了多久队。调用结束才记：进行中的调用不出现在
    /// 统计表里（见 [`Self::snapshot`] 的说明）。
    pub(crate) fn add_queue_time(&self, fn_name: &str, waited: Duration) {
        if waited.is_zero() {
            return;
        }
        lock(&self.functions)
            .entry(fn_name.to_string())
            .or_default()
            .queue_time += waited;
    }

    /// 一次带归属的调用结束：记到那个扩展点名下。
    pub(crate) fn record_site(
        &self,
        site: &str,
        elapsed: Duration,
        waited: Duration,
        err: Option<&PluginError>,
    ) {
        let mut sites = lock(&self.sites);
        let stats = sites.entry(site.to_string()).or_default();
        stats.calls += 1;
        stats.errors += u64::from(err.is_some());
        stats.failures += u64::from(err.is_some_and(PluginError::is_runtime_failure));
        stats.total_time += elapsed;
        stats.max_time = stats.max_time.max(elapsed);
        stats.queue_time += waited;
    }

    /// 脚本执行完了一次。
    fn record(&self, fn_name: &str, elapsed: Duration, err: Option<&PluginError>) {
        let mut table = lock(&self.functions);
        let stats = table.entry(fn_name.to_string()).or_default();
        stats.calls += 1;
        stats.total_time += elapsed;
        stats.max_time = stats.max_time.max(elapsed);
        if let Some(err) = err {
            stats.errors += 1;
            stats.failures += u64::from(err.is_runtime_failure());
        }
    }

    /// 脚本本身跑完了、宿主在它之后报错（内存状态超限）：这次调用按
    /// 运行错误计。
    pub(crate) fn mark_failure(&self, fn_name: &str) {
        let mut table = lock(&self.functions);
        let stats = table.entry(fn_name.to_string()).or_default();
        stats.errors += 1;
        stats.failures += 1;
    }
}

/// 插件的执行态：一次只属于一个线程（宿主持插件执行锁期间独占），
/// 调用之间由宿主保管。manifest / 状态等元数据不在这里——它们要能在
/// 脚本调用进行中被别的线程查询，见 `host::PluginSlot`。
pub(crate) struct LoadedPlugin {
    /// 调用统计。与 `host::PluginSlot::stats` 是同一个表：装载时
    /// `plugin_init` 在登记项建好之前就跑，也要记上。
    pub(crate) stats: Arc<StatsTable>,
    pub(crate) engine: Engine,
    /// source 模式：入口脚本 AST。grain 模式下为空 AST。
    pub(crate) ast: rhai::AST,
    /// grain 模式：入口字节码程序（`Program::read` 已过验证器 + ABI/Caps
    /// 校验）。函数分发仍走 [`Self::engine`]（权限/限额/超时全部照常）。
    pub(crate) program: Option<rhai::grain::SharedProgram>,
    /// grain 模式 has_fn 数据源（编译工具固化的函数表；见 [`crate::sign`]）。
    pub(crate) fn_table: Vec<crate::sign::FnEntry>,
    pub(crate) scope: rhai::Scope<'static>,
    /// 本插件专属墙钟计时器：同插件的调用串行，arm/检查之间没有竞争。
    pub(crate) timer: Arc<EngineTimer>,
    /// 运行错误时间环（熔断用）。
    pub(crate) errors: VecDeque<Instant>,
    /// 最近一次运行错误全文（详情页展示；加载/重载时清空）。
    pub(crate) last_error: Option<String>,
    /// 清单申请了、但宿主授权集没给的权限（按名排序）。引擎按剩余权限
    /// 构建，这些权限对应的宿主函数不存在。
    pub(crate) denied: Vec<String>,
    /// 熔断簿记：连续熔断次数（恢复冷却按它退避）、最近一次熔断时刻
    /// （None = 没有处于熔断，手动禁用会清掉）、最近一次自动恢复时刻
    /// （健康运行满一个窗口后清零退避）。
    pub(crate) breaker_trips: u32,
    pub(crate) tripped_at: Option<Instant>,
    pub(crate) recovered_at: Option<Instant>,
    /// 上一次重新初始化中途失败：之后的 `enable` 要从头初始化，不能只调
    /// `plugin_enable`。
    pub(crate) init_failed: bool,
    /// 各扩展点（命令、界面、hook 事件）自己的熔断簿记。带归属的调用出错
    /// 记在这里，达到阈值只停那个扩展点。
    pub(crate) sites: HashMap<String, SiteBreaker>,
}

/// 一个扩展点的熔断簿记，字段含义同 [`LoadedPlugin`] 里的插件级簿记。
#[derive(Default)]
pub(crate) struct SiteBreaker {
    pub(crate) errors: VecDeque<Instant>,
    pub(crate) trips: u32,
    pub(crate) tripped_at: Option<Instant>,
    /// 熔断原因：再调用时原样放进 `PluginError::Tripped`。
    pub(crate) reason: String,
}

impl LoadedPlugin {
    /// 调用插件内某个函数；返回值转 JSON。宿主唯一执行入口，所以
    /// tracing span 和调用统计都记在这里。
    /// `manifest` 是该插件的清单，`handles` 供缺权限诊断查宿主登记的权限。
    pub(crate) fn call(
        &mut self,
        handles: &HostHandles,
        manifest: &PluginManifest,
        timeout: Option<Duration>,
        fn_name: &str,
        args: &[serde_json::Value],
    ) -> Result<serde_json::Value, PluginError> {
        let span = tracing::span!(
            target: "pluginkit",
            tracing::Level::DEBUG,
            "pluginkit.call",
            plugin = manifest.id,
            function = fn_name,
        );
        let _enter = span.enter();
        let started = Instant::now();
        self.timer.arm(timeout);
        let dargs: Vec<Dynamic> = args.iter().map(json_to_dynamic).collect();
        let result = if let Some(program) = &self.program {
            // grain 模式：每次调用起一个 Vm（只借 &Engine，避免自引用）。
            // Vm::call_fn 语义镜像 Engine::call_fn：先跑主 chunk 再进函数。
            rhai::grain::Vm::new(&self.engine).call_fn(&mut self.scope, program, fn_name, dargs)
        } else {
            self.engine
                .call_fn(&mut self.scope, &self.ast, fn_name, dargs)
        };
        let result = match result {
            Ok(d) => Ok(dynamic_to_json(&d)),
            Err(e) => {
                let mut err = PluginError::from_eval(e, timeout.map(|t| t.as_millis() as u64));
                // "Function not found" 的权限诊断：函数很可能因缺权限而
                // 不存在（gating = 函数不存在），反查能力表补一条提示。
                // 嵌套调用包裹成 ErrorInFunctionCall 时归入 Runtime，同样补查。
                let msg_ref = match &mut err {
                    PluginError::FnMissing(msg) | PluginError::Runtime(msg) => Some(msg),
                    _ => None,
                };
                if let Some(msg) = msg_ref {
                    if let Some(hint) =
                        missing_fn_permission_hint(msg, manifest, handles, &self.denied)
                    {
                        msg.push_str(&hint);
                    }
                    // grain 产物已知的 FN_PTR 边界：闭包传给原生高阶函数
                    // （map/filter 等）时，引擎按名字回调找不到编译函数。
                    if self.program.is_some() && msg.contains("anon$") {
                        msg.push_str(
                            "；grain 字节码模式不支持把闭包传给 map/filter 等原生函数，请改用 for 循环",
                        );
                    }
                }
                Err(err)
            }
        };
        let elapsed = started.elapsed();
        self.stats.record(fn_name, elapsed, result.as_ref().err());
        tracing::debug!(
            target: "pluginkit",
            code = result.as_ref().err().map_or("ok", PluginError::code),
            elapsed_us = elapsed.as_micros() as u64,
            "调用结束"
        );
        result
    }

    /// 入口产物是否定义了某个顶层函数。source 模式查 AST；grain 模式查
    /// 编译期固化的函数表 sidecar（rhai `Program` 不公开枚举 API）。
    pub(crate) fn has_fn(&self, name: &str) -> bool {
        if let Some(_program) = &self.program {
            return self.fn_table.iter().any(|f| f.name == name);
        }
        self.ast.iter_functions().any(|f| f.name == name)
    }

    /// 跨调用保留的内存状态（顶层变量）的估算字节数是否超过 `limit`。
    /// 超过了就提前返回，不量完。
    pub(crate) fn state_exceeds(&self, limit: usize) -> bool {
        let mut remaining = limit.max(1);
        for (_, _, value) in self.scope.iter_raw() {
            remaining -= dynamic_size(value, remaining, 0);
            if remaining == 0 {
                return true;
            }
        }
        false
    }

    pub(crate) fn reset_scope(&mut self) -> Result<(), PluginError> {
        self.scope = rhai::Scope::new();
        self.sites.clear();
        if let Some(program) = &self.program {
            return rhai::grain::Vm::new(&self.engine)
                .run_with_scope(&mut self.scope, program)
                .map_err(|e| PluginError::Runtime(e.to_string()));
        }
        self.engine
            .run_ast_with_scope(&mut self.scope, &self.ast)
            .map_err(|e| PluginError::Runtime(e.to_string()))
    }
}

/// 量内存状态时最多走进多少层嵌套。更深的状态按超限处理：递归量深嵌套
/// 的结构有爆栈风险，而状态嵌套一百层在实际插件里不会出现。
const MAX_STATE_DEPTH: u32 = 100;

/// `value` 的估算字节数，最多量到 `remaining`：返回值不小于 `remaining`
/// 就表示至少有 `remaining` 这么多。每个值按 [`Dynamic`] 自身的大小计，
/// 字符串、blob 加内容长度，map 加键的长度，数组和 map 计入子项，柯里化
/// 的函数指针计入它带的参数（闭包捕获的变量存在这里）。
fn dynamic_size(value: &Dynamic, remaining: usize, depth: u32) -> usize {
    let atom = std::cmp::min(std::mem::size_of::<Dynamic>(), remaining);
    if remaining == atom || depth > MAX_STATE_DEPTH {
        return remaining;
    }
    let mut rest = remaining - atom;
    if let Ok(s) = value.as_immutable_string_ref() {
        rest -= s.len().min(rest);
    } else if let Ok(blob) = value.as_blob_ref() {
        rest -= blob.len().min(rest);
    } else if let Ok(arr) = value.as_array_ref() {
        for item in arr.iter() {
            rest -= dynamic_size(item, rest, depth + 1);
            if rest == 0 {
                return remaining;
            }
        }
    } else if let Ok(map) = value.as_map_ref() {
        for (key, item) in map.iter() {
            rest -= key.len().min(rest);
            rest -= dynamic_size(item, rest, depth + 1);
            if rest == 0 {
                return remaining;
            }
        }
    } else if value.is::<rhai::FnPtr>() {
        let f = value.clone().cast::<rhai::FnPtr>();
        for item in f.curry() {
            rest -= dynamic_size(item, rest, depth + 1);
            if rest == 0 {
                return remaining;
            }
        }
    }
    remaining - rest
}

/// 脚本侧运行时错误（`EvalAltResult::ErrorRuntime` 包装），宿主函数向脚本
/// 报错的统一出口。宿主经 [`crate::EngineHook`] 注册的原生函数也用它——
/// 运行时错误计入调用它的插件的熔断。
pub fn script_err(msg: impl Into<String>) -> Box<rhai::EvalAltResult> {
    Box::new(rhai::EvalAltResult::ErrorRuntime(
        msg.into().into(),
        rhai::Position::NONE,
    ))
}

/// "Function not found" 的权限诊断：rhai 报错的签名形如 `foo (…)`，
/// 取函数名反查能力表（内置 + 宿主登记）；插件确实缺该权限时给出可
/// 直接行动的提示——清单没申请和宿主没授予是两种不同的修法，分开说。
fn missing_fn_permission_hint(
    signature: &str,
    manifest: &PluginManifest,
    handles: &HostHandles,
    denied: &[String],
) -> Option<String> {
    let name = signature.split(['(', ' ']).next()?.trim();
    let host = lock_read(&handles.host_permissions);
    // 权限已申请仍找不到：是真没定义，别误导
    let permission = crate::capabilities::required_permission(&host, name)?;
    if denied.iter().any(|p| p == permission) {
        return Some(format!(
            "；{name:?} 是宿主 API，需要 {permission:?} 权限，但宿主没有把它授予本插件"
        ));
    }
    // 权限已申请也已授予仍找不到：是真没定义，别误导
    if manifest.permission_set().contains(permission) {
        return None;
    }
    Some(format!(
        "；{name:?} 是宿主 API，需要 manifest permissions 申请 {permission:?} 权限"
    ))
}

/// `ui` 权限的附加门：宿主已注册 UiDelegate 才注册 ui_* 函数（否则插件
/// 调了也没人消费，宁可不存在——与权限 gating 同一哲学）。
pub(crate) fn ui_ready(handles: &HostHandles) -> bool {
    lock_read(&handles.ui).is_some()
}

/// 给引擎套上策略的资源限额与编译期封锁。正式引擎与热重载预检引擎
/// 必须共用（否则同一脚本"初载通过、重载被拒"）。
pub(crate) fn apply_limits(engine: &mut Engine, policy: &SandboxPolicy) {
    engine.set_max_operations(policy.max_operations);
    engine.set_max_call_levels(policy.max_call_levels);
    engine.set_max_string_size(policy.max_string_size);
    engine.set_max_array_size(policy.max_array_size);
    engine.set_max_map_size(policy.max_map_size);
    // 描述树字面量较深（vstack>children>hstack>…），两个深度都给到 policy 值
    engine.set_max_expr_depths(policy.max_expr_depth, policy.max_expr_depth);
    for sym in &policy.disabled_symbols {
        engine.disable_symbol(sym);
    }
}

/// 热重载预检引擎：与正式引擎同限额，但不注册宿主 API（只编译不运行）。
/// 也是 grain 构建工具（pluginkit-build）的编译引擎，pub 供 bin 使用。
pub fn build_probe_engine(policy: &SandboxPolicy) -> Engine {
    let mut engine = Engine::new();
    apply_limits(&mut engine, policy);
    engine
}

pub(crate) fn push_log(handles: &HostHandles, plugin_id: &str, level: LogLevel, msg: &str) {
    push_log_kv(handles, plugin_id, level, msg, None);
}

/// push_log 的结构化变体（roadmap §4.6 log_kv）：kv 已在 host_api 层校验为
/// object map，这里原样入环。旧调用方（宿主自产日志）走 push_log = kv None。
pub(crate) fn push_log_kv(
    handles: &HostHandles,
    plugin_id: &str,
    level: LogLevel,
    msg: &str,
    kv: Option<serde_json::Value>,
) {
    lock(&handles.logs).push(
        LogEntry {
            ts_ms: now_ms(),
            plugin_id: plugin_id.to_string(),
            level,
            message: msg.to_string(),
            // 先克隆再留 kv 供 tracing 桥——日志量级小，克隆可忽略
            kv: kv.clone(),
        },
        handles.log_cap,
    );
    // tracing 桥（devtools P1-D）：插件日志统一进 tracing，宿主侧接任意
    // sink（文件/console/订阅层）都能看到，不必各自手写。kv 有值时以紧凑
    // JSON 附加——tracing 订阅方也能拿到结构化字段，不必再接 take_logs。
    match level {
        LogLevel::Info => {
            if let Some(kv) = kv.as_ref() {
                tracing::info!(target: "pluginkit", plugin = %plugin_id, kv = %kv, "{msg}");
            } else {
                tracing::info!(target: "pluginkit", plugin = %plugin_id, "{msg}");
            }
        }
        LogLevel::Warn => {
            if let Some(kv) = kv.as_ref() {
                tracing::warn!(target: "pluginkit", plugin = %plugin_id, kv = %kv, "{msg}");
            } else {
                tracing::warn!(target: "pluginkit", plugin = %plugin_id, "{msg}");
            }
        }
        LogLevel::Error => {
            if let Some(kv) = kv.as_ref() {
                tracing::error!(target: "pluginkit", plugin = %plugin_id, kv = %kv, "{msg}");
            } else {
                tracing::error!(target: "pluginkit", plugin = %plugin_id, "{msg}");
            }
        }
    }
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
