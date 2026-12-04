//! PluginHost：插件宿主。加载/卸载/禁用/热重载、命令与钩子分发、熔断、日志。
//!
//! 线程模型：`PluginHost` 是 `Send + Sync`——全部方法 `&self` + 内部可变，
//! 可经 `Arc` 跨线程共享。**插件间并行、插件内串行**：每个插件一把执行锁
//! （脚本的持久 Scope 只有一份），不同插件的调用同时跑。锁序固定为
//! 插件表 → 插件执行锁 → 各张共享表（注册表/存储/日志…）；脚本从不在
//! 持有表锁时运行，所以没有环。

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use crate::error::PluginError;
use crate::manifest::PluginManifest;
use crate::plugin::UiDelegate;
use crate::plugin::{
    HookScope, HostHandles, LoadedPlugin, LogLevel, LogRing, PluginState, PluginStats, StatsTable,
    lock, lock_read, lock_write, push_log,
};
use crate::policy::{BreakerConfig, SandboxPolicy};
use crate::registry::Registry;
use crate::storage::{JsonFileStore, MemoryStore, RedbStore, StorageStore};

mod loader;
mod storage;
#[cfg(test)]
mod tests;

pub(crate) use loader::{notify_disabled, signature_error};

#[derive(Debug, Clone)]
pub enum HostEvent {
    Loaded {
        plugin_id: String,
    },
    Unloaded {
        plugin_id: String,
    },
    /// 手动禁用。
    Disabled {
        plugin_id: String,
        reason: String,
    },
    /// 熔断自动禁用。
    AutoDisabled {
        plugin_id: String,
        reason: String,
    },
    Enabled {
        plugin_id: String,
    },
    /// 某个扩展点（命令、界面、hook 事件）熔断；插件本身仍然启用。
    SiteTripped {
        plugin_id: String,
        site: String,
        reason: String,
    },
    Reloaded {
        plugin_id: String,
    },
}

/// 事件队列的唤醒回调（见 [`PluginHost::set_event_wake_fn`]）。
pub type HostWakeFn = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug)]
pub struct HookOutcome {
    pub plugin_id: String,
    pub result: Result<serde_json::Value, PluginError>,
}

/// 入口产物：source 模式是脚本文本，grain 模式是已加载的字节码程序 +
/// 编译期函数表（见 [`crate::sign::read_fn_table`]）。
#[derive(Debug)]
enum PluginArtifact {
    Source(String),
    Grain {
        program: rhai::grain::SharedProgram,
        fn_table: Vec<crate::sign::FnEntry>,
    },
}

/// 一个已加载插件在宿主侧的登记项。执行态互斥；manifest 与状态放在执行锁
/// 外——查询它们不排在一次进行中的脚本调用后面。
pub(crate) struct PluginSlot {
    pub(crate) manifest: Arc<PluginManifest>,
    pub(crate) dir: Option<PathBuf>,
    state: RwLock<PluginState>,
    exec: Mutex<LoadedPlugin>,
    /// 调用统计（[`PluginHost::call_stats`]）。在执行锁外，调用进行中也读得到。
    stats: Arc<StatsTable>,
}

pub struct PluginHost {
    pub(crate) policy: SandboxPolicy,
    /// 签名闸门的当前值：`policy.require_signed` 只是构造初值，运行期经
    /// [`PluginHost::set_require_signed`] 翻转。
    require_signed: AtomicBool,
    pub(crate) breaker: BreakerConfig,
    /// 安装包的解压限额（[`PluginHost::set_install_limits`]）。
    pub(crate) install_limits: RwLock<crate::install::InstallLimits>,
    pub(crate) handles: Arc<HostHandles>,
    pub(crate) plugins: RwLock<BTreeMap<String, Arc<PluginSlot>>>,
    events: Mutex<Vec<HostEvent>>,
    event_wake: RwLock<Option<HostWakeFn>>,
    /// `poll_tasks` 泵互斥：进度→完成的回投顺序在多线程并发泵下依然成立。
    pump: Mutex<()>,
    /// 有插件处于熔断等待恢复：置位时 `poll_tasks` 才去逐个检查冷却，
    /// 平时是 O(1)。
    recovery_pending: AtomicBool,
}

/// 一次调用在熔断里的归属：`name` 是扩展点的名字（命令、界面、hook
/// 事件），出错只记到它名下；None 按整个插件计。`probe` 表示这次是扩展点
/// 熔断冷却后的探测。
struct CallSite<'a> {
    name: Option<&'a str>,
    probe: bool,
    policy: Arc<dyn crate::policy::BreakerPolicy>,
}

/// 熔断自动恢复的判定结果。
enum Recovery {
    /// 不是待恢复的熔断插件：手动禁用的，或策略不自动恢复。
    NotApplicable,
    /// 冷却还没到。
    Waiting,
    /// 这次调用触发了恢复：成功则插件回到活跃，失败则继续冷却。
    Done(Result<(), PluginError>),
}

impl PluginHost {
    pub fn new(policy: SandboxPolicy, breaker: BreakerConfig) -> Self {
        Self::with_storage(policy, breaker, MemoryStore::new())
    }

    /// 存储持久化后端变体：redb 单文件，写操作即提交（ACID）。
    /// 打开/创建失败直接报错给调用方（磁盘路径问题要在启动期暴露，
    /// 不能等插件第一次 storage_set 才发现）。
    pub fn with_redb_storage(
        policy: SandboxPolicy,
        breaker: BreakerConfig,
        path: &Path,
    ) -> Result<Self, PluginError> {
        let store = RedbStore::open(path).map_err(|e| PluginError::Storage(e.to_string()))?;
        Ok(Self::with_storage(policy, breaker, store))
    }

    /// 存储按插件分文件变体：`<root>/<plugin_id>.json`（JsonFileStore）。
    /// 内存速度 + 宿主在节流点调 [`PluginHost::storage_flush_dirty`] 批量
    /// 刷盘，单插件损坏半径（一文件坏只丢一插件）。root 不可创建时报错
    /// 给调用方（磁盘问题要在启动期暴露）。
    pub fn with_json_storage(
        policy: SandboxPolicy,
        breaker: BreakerConfig,
        root: &Path,
    ) -> Result<Self, PluginError> {
        let store = JsonFileStore::open(root).map_err(|e| PluginError::Storage(e.to_string()))?;
        Ok(Self::with_storage(policy, breaker, store))
    }

    /// 自定义存储后端：`store` 实现 [`StorageStore`] 即可接入（SQL / Redis /
    /// 加密文件……由宿主定）。后端的方法在存储锁内被调用，所以它会挡住
    /// 其他线程的 `storage_*`——每次调用应保持在一次表操作的量级。
    pub fn with_storage(
        policy: SandboxPolicy,
        breaker: BreakerConfig,
        store: impl StorageStore + Send + 'static,
    ) -> Self {
        let require_signed = policy.require_signed;
        let mut tasks = crate::tasks::TaskCenter::new();
        tasks.set_max_pending_per_plugin(policy.max_pending_tasks_per_plugin);
        Self {
            handles: Arc::new(HostHandles {
                registry: Arc::new(RwLock::new(Registry::new())),
                storage: Arc::new(Mutex::new(Box::new(store))),
                logs: Arc::new(Mutex::new(LogRing::default())),
                log_cap: 1000,
                tasks: Arc::new(tasks),
                handlers: Arc::new(RwLock::new(crate::handlers::HandlerTable::default())),
                ui: RwLock::new(None),
                known_events: RwLock::new(crate::plugin::default_known_events()),
                hook_permissions: RwLock::new(HashMap::new()),
                files_root: RwLock::new(None),
                file_export: RwLock::new(None),
                image_roots: RwLock::new(Vec::new()),
                image_cache: RwLock::new(HashMap::new()),
                engine_hooks: RwLock::new(Vec::new()),
                host_permissions: RwLock::new(Default::default()),
                extension_kinds: RwLock::new(HashMap::new()),
                grants: RwLock::new(HashMap::new()),
                descriptor: RwLock::new(None),
                manifest_sections: RwLock::new(Vec::new()),
                breaker_policy: RwLock::new(Arc::new(crate::policy::DefaultBreakerPolicy)),
                script_fns: RwLock::new(HashMap::new()),
                secret_store: RwLock::new(None),
            }),
            policy,
            require_signed: AtomicBool::new(require_signed),
            breaker,
            install_limits: RwLock::new(crate::install::InstallLimits::default()),
            plugins: RwLock::new(BTreeMap::new()),
            events: Mutex::new(Vec::new()),
            event_wake: RwLock::new(None),
            pump: Mutex::new(()),
            recovery_pending: AtomicBool::new(false),
        }
    }

    /// 插件入口是否定义了某个顶层函数（内省：可选回调存在与否）。
    pub fn plugin_has_fn(&self, plugin_id: &str, fn_name: &str) -> Option<bool> {
        Some(lock(&self.slot(plugin_id)?.exec).has_fn(fn_name))
    }

    /// 单次脚本调用的默认墙钟时间片（`SandboxPolicy::call_timeout`）。
    pub fn call_timeout(&self) -> Option<std::time::Duration> {
        self.policy.call_timeout
    }

    /// 换熔断策略：哪些错误计入、熔断后是否自动恢复。对之后的错误生效。
    pub fn set_breaker_policy(&self, policy: Arc<dyn crate::policy::BreakerPolicy>) {
        *lock_write(&self.handles.breaker_policy) = policy;
    }

    /// 运行期切换签名闸门（[`SandboxPolicy::require_signed`]）：之后的
    /// `load_dir` / `load_manifest` / `reload_from_dir`（以及被它一并管住的
    /// `reload_script`）立即按新值执行。**已加载的插件原样保留**——收紧
    /// 之后哪些插件该卸载由调用方决定（先 [`Self::signature_status`] 再
    /// [`Self::unload`]），库不替宿主做带副作用的猜测。可信公钥表与
    /// 安装包的强制验签（[`Self::install_zip_signed`]）不受影响。
    pub fn set_require_signed(&self, require: bool) {
        self.require_signed.store(require, Ordering::Relaxed);
    }

    /// 当前签名闸门状态（[`Self::set_require_signed`]）。
    pub fn require_signed(&self) -> bool {
        self.require_signed.load(Ordering::Relaxed)
    }

    /// 扩充宿主已知 hook 事件列表（须在加载插件之前调用）。新事件按广播
    /// 投递；定向事件用 [`Self::declare_hook_event`] 登记。插件注册未知
    /// 事件时不拒绝，但会给出警告日志。
    pub fn set_known_hook_events(&self, events: Vec<String>) {
        let mut known = lock_write(&self.handles.known_events);
        for e in events {
            known.entry(e).or_insert(HookScope::Broadcast);
        }
    }

    /// 扩充宿主已知 hook 事件（便利版：&str 列表）。
    pub fn add_known_hook_events(&self, events: &[&str]) {
        self.set_known_hook_events(events.iter().map(|s| s.to_string()).collect());
    }

    /// 登记一个 hook 事件的投递范围。登记后它即为已知事件；重复登记
    /// 覆盖范围，并撤掉这个事件此前声明的订阅权限（见
    /// [`Self::set_hook_permission`]）。随时可以调：范围在投递和订阅时读。
    pub fn declare_hook_event(&self, event: &str, scope: HookScope) {
        lock_write(&self.handles.known_events).insert(event.to_string(), scope);
        lock_write(&self.handles.hook_permissions).remove(event);
    }

    /// 声明订阅某个事件所需的权限：没有该权限的插件 `register_hook` 这个
    /// 事件时同步报错，连事件的内容都收不到（`ui_event` 这类定向事件之外，
    /// 宿主自己的敏感事件也可以这样圈起来）。`None` 撤掉声明。事件此前
    /// 没登记过的话，同时登记为广播。随时可以调：权限在订阅时读。
    pub fn set_hook_permission(&self, event: &str, permission: Option<&str>) {
        let mut permissions = lock_write(&self.handles.hook_permissions);
        match permission {
            Some(permission) => {
                permissions.insert(event.to_string(), permission.to_string());
            }
            None => {
                permissions.remove(event);
            }
        }
        drop(permissions);
        lock_write(&self.handles.known_events)
            .entry(event.to_string())
            .or_insert(HookScope::Broadcast);
    }

    /// 订阅某个事件所需的权限；宿主没声明返回 None。
    pub fn hook_permission(&self, event: &str) -> Option<String> {
        lock_read(&self.handles.hook_permissions)
            .get(event)
            .cloned()
    }

    /// 某事件的投递范围；宿主没登记过的事件返回 None。
    pub fn hook_scope(&self, event: &str) -> Option<HookScope> {
        lock_read(&self.handles.known_events).get(event).copied()
    }

    /// 注册 UI 回调桥。`ui_toast`、`ui_open_modal` 这些函数在引擎构建期按
    /// 「有没有回调桥」注册，所以第一次注册对已加载的插件也要生效：它们
    /// 重建引擎并重新初始化（内存状态清空，等同换授权集）。之后再换成别的
    /// 回调桥不需要重建，插件调用时读的是当前那一个。
    pub fn set_ui_delegate(&self, ui: std::sync::Arc<dyn UiDelegate>) {
        let first = lock_write(&self.handles.ui).replace(ui).is_none();
        if first {
            self.rebuild_engines("界面回调桥", |_| true);
        }
    }

    /// 注册/覆盖具名宿主处理器（插件脚本 `host_call(name, payload)` 调用）。
    /// `host_call` 函数在「至少有一个处理器」时才注册：第一个处理器对已
    /// 加载的插件也要生效，它们重建引擎并重新初始化；之后的增删改立即
    /// 生效，不用重建。处理器的 `permission` 若是宿主自定义的，自动视为
    /// 已知（manifest 申请它不再告警）。
    pub fn set_host_handler(
        &self,
        name: &str,
        permission: &str,
        func: crate::handlers::HostHandlerFn,
    ) {
        let first = {
            let mut handlers = lock_write(&self.handles.handlers);
            let first = handlers.is_empty();
            handlers.set(name, permission, func);
            first
        };
        lock_write(&self.handles.host_permissions).register_if_new(permission);
        if first {
            self.rebuild_engines("宿主处理器", |_| true);
        }
    }

    /// 登记宿主自定义权限（加载插件之前或之后都行，之后的加载按新表判定）。
    /// 之后 manifest 申请它不再告警；`functions` 列出它门控的宿主函数
    /// （引擎钩子注册的原生函数），脚本漏申请时「Function not found」的
    /// 诊断提示会指向这个权限。同名重复登记 = 覆盖。host_call 处理器的
    /// 权限不必在这里登记（[`Self::set_host_handler`] 自动视为已知）。
    pub fn register_permission(&self, permission: &str, functions: &[&str], description: &str) {
        lock_write(&self.handles.host_permissions).register(permission, functions, description);
    }

    /// 设置插件的授权集（用户批准的权限）。`None` = 清单申请的全部授予。
    /// 引擎按「申请 ∩ 授权」构建，没授予的权限对应的宿主函数不存在。
    /// 对已加载的插件立即生效：重建引擎，活跃的重新初始化，禁用的只换
    /// 引擎；没加载的在下一次装载时生效。重新初始化失败时插件留在
    /// 禁用态，错误原样返回。
    pub fn set_plugin_grants(
        &self,
        plugin_id: &str,
        granted: Option<HashSet<String>>,
    ) -> Result<(), PluginError> {
        {
            let mut grants = lock_write(&self.handles.grants);
            match granted {
                Some(set) => {
                    grants.insert(plugin_id.to_string(), set);
                }
                None => {
                    grants.remove(plugin_id);
                }
            }
        }
        if self.slot(plugin_id).is_some() {
            self.restart(plugin_id)?;
        }
        Ok(())
    }

    /// 插件的授权集；没设置过返回 None（全部授予）。
    pub fn plugin_grants(&self, plugin_id: &str) -> Option<HashSet<String>> {
        lock_read(&self.handles.grants).get(plugin_id).cloned()
    }

    /// 清单申请了、但授权集没给的权限（按名排序）。没授予的权限对应的
    /// 宿主函数不存在，脚本调用时的报错会指到这里。
    pub fn denied_permissions(&self, plugin_id: &str) -> Vec<String> {
        self.slot(plugin_id)
            .map(|s| lock(&s.exec).denied.clone())
            .unwrap_or_default()
    }

    /// 清单申请的权限里实际生效的那部分：没设授权集就是全部，设了取
    /// 「申请 ∩ 授权」。第二个返回值是被拒的权限（按名排序）。
    pub(crate) fn effective_permissions(
        &self,
        plugin_id: &str,
        requested: &HashSet<String>,
    ) -> (HashSet<String>, Vec<String>) {
        let Some(granted) = lock_read(&self.handles.grants).get(plugin_id).cloned() else {
            return (requested.clone(), Vec::new());
        };
        let mut denied: Vec<String> = requested.difference(&granted).cloned().collect();
        denied.sort();
        let effective = requested.intersection(&granted).cloned().collect();
        (effective, denied)
    }

    /// 安装宿主描述文件（装载插件之前调用）：权限、hook 事件的投递范围
    /// 立即生效；任务类型、`host_call` 处理器、`x_*` 节点记下名字，供
    /// 运行期报错和文档生成用。重复安装以后一次为准。
    pub fn install_host_descriptor(&self, descriptor: &crate::HostDescriptor) {
        descriptor.install(self);
        *lock_write(&self.handles.descriptor) = Some(Arc::new(descriptor.clone()));
    }

    /// 插件清单声明的宿主（`host` / `min_host_version`）与宿主在描述文件
    /// 里声明的 `id` / `version` 是否相符。装载和安装都过这里，宿主在装、
    /// 启用的确认界面也可以先调。插件没声明宿主、或相符时返回 Ok；不符
    /// 返回 [`PluginError::HostMismatch`]。宿主没装描述文件、或描述文件没
    /// 写 `id` / `version` 时无从核对，只打告警日志，不拒绝。
    pub fn check_plugin_host(&self, manifest: &PluginManifest) -> Result<(), PluginError> {
        let Some(wanted) = manifest.host.as_deref() else {
            return Ok(());
        };
        let descriptor = lock_read(&self.handles.descriptor).clone();
        let (id, version) = match &descriptor {
            Some(descriptor) => (descriptor.id.clone(), descriptor.version.clone()),
            None => (None, None),
        };
        if let Some(id) = &id {
            if id != wanted {
                return Err(PluginError::HostMismatch {
                    wanted: wanted.to_string(),
                    have: id.clone(),
                });
            }
        } else {
            push_log(
                &self.handles,
                &manifest.id,
                LogLevel::Warn,
                &format!(
                    "插件声明面向宿主 {wanted:?}，但宿主没有声明自己的 id（pluginkit-host.toml 顶层的 id），无法核对"
                ),
            );
        }
        if let Some(min) = &manifest.min_host_version {
            match &version {
                Some(version) => {
                    let up_to_date = crate::manifest::compare_versions(version, min)
                        .is_some_and(|order| order != std::cmp::Ordering::Less);
                    if !up_to_date {
                        return Err(PluginError::HostMismatch {
                            wanted: format!("{wanted} >= {min}"),
                            have: format!("{wanted} {version}"),
                        });
                    }
                }
                None => push_log(
                    &self.handles,
                    &manifest.id,
                    LogLevel::Warn,
                    &format!(
                        "插件要求宿主 {wanted:?} >= {min}，但宿主没有声明自己的版本（pluginkit-host.toml 顶层的 version），无法核对"
                    ),
                ),
            }
        }
        Ok(())
    }

    /// 已安装的宿主描述文件。
    pub fn host_descriptor(&self) -> Option<Arc<crate::HostDescriptor>> {
        lock_read(&self.handles.descriptor).clone()
    }

    /// 宿主认领的清单段名：装载、安装、验签解析 `plugin.kdl` 时，这些顶层
    /// 节点原样保存在 [`crate::PluginManifest::section`]。
    pub fn manifest_sections(&self) -> Vec<String> {
        lock_read(&self.handles.manifest_sections).clone()
    }

    /// 权限是否已知：内置表或宿主登记过的。
    pub fn permission_known(&self, permission: &str) -> bool {
        crate::capabilities::permission_known(
            &lock_read(&self.handles.host_permissions),
            permission,
        )
    }

    /// 这个宿主的完整 API 面：权限组 → 函数签名（排序）。内置的全部宿主
    /// 函数（按最大权限面枚举），加上宿主经 [`Self::add_engine_hook`]、
    /// [`Self::add_package`] 登记的原生函数。原生函数按
    /// [`Self::register_permission`] 或描述文件 `[[permissions]] functions`
    /// 登记的归属分组，没登记归属的在 `"host"` 组。
    ///
    /// 生成宿主自己的插件 API 文档用。只在钩子里按某个权限门控、而那个
    /// 权限又没登记过的函数，这里看不到。
    pub fn api_surface(&self) -> BTreeMap<String, Vec<String>> {
        let mut surface = crate::host_api::api_surface(&self.policy);
        let hooks = lock_read(&self.handles.engine_hooks).clone();
        if hooks.is_empty() {
            return surface;
        }
        // 钩子按 ctx.permissions 门控：枚举时给全部已知权限，拿到最大的面
        let permissions: HashSet<String> = crate::capabilities::known_permissions()
            .map(str::to_string)
            .chain(
                lock_read(&self.handles.host_permissions)
                    .iter()
                    .map(|(name, _)| name.to_string()),
            )
            .collect();
        let manifest = PluginManifest::default();
        let ctx = crate::host_api::EngineCtx {
            plugin_id: "",
            manifest: &manifest,
            permissions: &permissions,
        };
        let mut engine = rhai::Engine::new();
        let builtin: HashSet<String> = engine.gen_fn_signatures(false).into_iter().collect();
        for hook in &hooks {
            hook(&mut engine, &ctx);
        }
        let host_permissions = lock_read(&self.handles.host_permissions);
        let mut added: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for signature in engine.gen_fn_signatures(false) {
            if builtin.contains(&signature) {
                continue;
            }
            let name = signature.split(['(', ' ']).next().unwrap_or_default();
            let group =
                crate::capabilities::required_permission(&host_permissions, name).unwrap_or("host");
            added
                .entry(group.to_string())
                .or_default()
                .insert(signature);
        }
        for (group, signatures) in added {
            surface.entry(group).or_default().extend(signatures);
        }
        for signatures in surface.values_mut() {
            signatures.sort();
        }
        surface
    }

    /// 宿主登记的全部权限（含处理器 / 扩展点种类带来的自动登记），按名字
    /// 排序。
    pub fn host_permissions(&self) -> Vec<crate::capabilities::HostPermission> {
        lock_read(&self.handles.host_permissions)
            .iter()
            .map(|(_, permission)| permission.clone())
            .collect()
    }

    /// 登记宿主自定义扩展点种类：持有 `permission` 的插件可在脚本里
    /// `register_extension(kind, …)` 登记，宿主经 [`Self::extensions_of`] 取回
    /// 并自行路由（`call_plugin_fn`）。`register_extension` 在「宿主登记过
    /// 种类」时才注册：第一个种类对已加载的插件也要生效，它们重建引擎并
    /// 重新初始化；之后的种类立即生效，不用重建。`permission` 若是宿主
    /// 自定义的，自动视为已知。登记随插件卸载 / 禁用一并摘除；带 id 的
    /// 登记在种类内全局唯一。
    pub fn register_extension_kind(&self, kind: &str, permission: &str) {
        self.install_extension_kind(crate::registry::ExtensionKind {
            name: kind.to_string(),
            permissions: vec![permission.to_string()],
            opts_schema: None,
            description: String::new(),
        });
    }

    /// 登记宿主自定义扩展点种类，可以要求多个权限、给 `opts` 声明 schema
    /// 和写说明。其余同 [`Self::register_extension_kind`]。名字为空、没有
    /// 权限、或 schema 用了不支持的关键字（见 [`crate::schema`]）时报错，
    /// 种类不登记。
    pub fn register_extension_kind_with(
        &self,
        kind: crate::registry::ExtensionKind,
    ) -> Result<(), String> {
        if kind.name.trim().is_empty() {
            return Err("扩展点种类的 name 不能为空".into());
        }
        if kind.permissions.is_empty() {
            return Err(format!("扩展点种类 {:?} 没写权限", kind.name));
        }
        if let Some(schema) = &kind.opts_schema
            && let Err(e) = crate::schema::check_supported(schema)
        {
            return Err(format!("扩展点种类 {:?} 的 {e}", kind.name));
        }
        self.install_extension_kind(kind);
        Ok(())
    }

    pub(crate) fn install_extension_kind(&self, kind: crate::registry::ExtensionKind) {
        for permission in &kind.permissions {
            lock_write(&self.handles.host_permissions).register_if_new(permission);
        }
        let first = lock_write(&self.handles.extension_kinds).is_empty();
        lock_write(&self.handles.extension_kinds).insert(kind.name.clone(), kind);
        if first {
            self.rebuild_engines("扩展点种类", |_| true);
        }
    }

    /// 宿主登记的全部扩展点种类，按名字排序。
    pub fn extension_kinds(&self) -> Vec<crate::registry::ExtensionKind> {
        let mut kinds: Vec<_> = lock_read(&self.handles.extension_kinds)
            .values()
            .cloned()
            .collect();
        kinds.sort_by(|a, b| a.name.cmp(&b.name));
        kinds
    }

    /// 某种类扩展点的全部登记（按注册顺序）。被禁用的插件的登记不在其中。
    pub fn extensions_of(&self, kind: &str) -> Vec<crate::registry::ExtensionEntry> {
        lock_read(&self.handles.registry).extensions_of(kind)
    }

    /// 任务回投的唤醒回调（见 [`crate::TaskWakeFn`]）：设了之后有任务结果 /
    /// 进度事件入队就通知，宿主不必定时轮询 [`Self::poll_tasks`]。`None` 取消。
    pub fn set_task_wake_fn(&self, wake: Option<crate::TaskWakeFn>) {
        self.handles.tasks.set_wake(wake);
    }

    /// 移除具名宿主处理器。已加载插件的 `host_call` 函数还在，再调这个
    /// 处理器时报「处理器不存在」。
    pub fn remove_host_handler(&self, name: &str) {
        lock_write(&self.handles.handlers).remove(name);
    }

    /// 注册兜底任务执行器（宿主启动时一次）。语义（roadmap §4.4）：
    /// 提交点先查 `add_task_runner` 的精确 kind 表，未命中且本 runner
    /// supports 该 kind 时才用它——支持多 kind 的"合集 runner"（如
    /// anyemu 的 AppTasks）与旧测试都走这条路。
    pub fn set_task_runner(&self, runner: std::sync::Arc<dyn crate::tasks::TaskRunner>) {
        *lock_write(&self.handles.tasks.runner) = Some(runner);
    }

    /// 按 kind 精确注册任务执行器（同名覆盖）。多来源解耦：rhai-httpx
    /// 提供 "http"、宿主业务提供自己的 kind，互不干扰。须在 task_run
    /// 之前调用（提交点动态查表，加载期无需预注册）。
    pub fn add_task_runner(
        &self,
        kind: &str,
        runner: std::sync::Arc<dyn crate::tasks::TaskRunner>,
    ) {
        self.handles.tasks.add_runner(kind, runner);
    }

    /// 给某类任务的 payload 声明 schema（JSON Schema 的一个子集，见
    /// [`crate::schema`]）：不合规的提交在 `task_run` 同步报错，runner 不会
    /// 收到它。`None` 撤掉。描述文件 `[[tasks]]` 的 `payload_schema` 是同一
    /// 件事的声明式写法。用了不支持的关键字时报错，schema 不登记。
    pub fn set_task_payload_schema(
        &self,
        kind: &str,
        schema: Option<serde_json::Value>,
    ) -> Result<(), String> {
        self.handles.tasks.set_payload_schema(kind, schema)
    }

    /// 某类任务的 payload schema；宿主没声明返回 None。
    pub fn task_payload_schema(&self, kind: &str) -> Option<serde_json::Value> {
        self.handles
            .tasks
            .payload_schema(kind)
            .map(|schema| (*schema).clone())
    }

    /// 设 / 撤某类任务的超时（`None` 撤掉）。到点还没交回结果的任务：
    /// 插件的 `on_task_done` 收到 `code` 为 `timeout` 的失败，未回投名额
    /// 立即释放，取消令牌置位（runner 覆写了 `run_with_cancel` 就能提前
    /// 收工），runner 之后交回的结果丢弃。已经提交的任务不受影响。
    /// 宿主描述文件 `[[tasks]]` 的 `timeout_ms` 是同一件事的声明式写法。
    pub fn set_task_timeout(&self, kind: &str, timeout: Option<std::time::Duration>) {
        self.handles.tasks.set_task_timeout(kind, timeout);
    }

    /// 换任务的后台执行器（默认每个任务一个 OS 线程）。传入线程池或
    /// async 运行时的封装后，任务有并发上限；已在跑的任务不受影响。
    pub fn set_task_executor(&self, executor: std::sync::Arc<dyn crate::tasks::TaskExecutor>) {
        self.handles.tasks.set_executor(executor);
    }

    /// 配置 files 能力域的沙箱根目录。None = 未配置，文件函数不注册。
    /// 沙箱根在引擎构建期读进去，所以改了之后已加载的、申请了 `files`
    /// 权限的插件重建引擎并重新初始化。插件文件固定在
    /// `<root>/<plugin_id>/` 下。
    pub fn set_files_root(&self, root: Option<PathBuf>) {
        let changed = {
            let mut current = lock_write(&self.handles.files_root);
            let changed = *current != root;
            *current = root;
            changed
        };
        lock_write(&self.handles.image_cache).clear();
        if changed {
            self.rebuild_engines("文件沙箱根目录", |m| {
                m.permissions.iter().any(|p| p == "files")
            });
        }
    }

    /// 宿主额外放行的图片目录：描述树的 `image` 节点除了插件自己的文件
    /// 沙箱，只能引用这些目录（含子目录）里的文件。传空表 = 只能用插件
    /// 自己的沙箱。封面缓存这类归宿主所有的目录由宿主在这里放行。
    pub fn set_image_roots(&self, roots: Vec<PathBuf>) {
        *lock_write(&self.handles.image_roots) = roots;
        lock_write(&self.handles.image_cache).clear();
    }

    /// 插件能不能在界面里显示 `path` 指向的本地图片：能就返回规范化后的
    /// 绝对路径，不能返回 None。
    ///
    /// 相对路径按插件自己的文件沙箱解析（须 `set_files_root`）；绝对路径
    /// 必须落在插件自己的沙箱或 [`Self::set_image_roots`] 放行的目录内。
    /// 符号链接按它指向的真实位置判定，所以链接到沙箱外也不行；文件不
    /// 存在同样返回 None。
    ///
    /// 放行过的路径会缓存，同一个（插件, 路径）再问直接返回；改沙箱根或
    /// 放行目录（上面两个方法）后缓存作废。
    pub fn resolve_image(&self, plugin_id: &str, path: &str) -> Option<PathBuf> {
        let cached = lock_read(&self.handles.image_cache)
            .get(&(plugin_id.to_string(), path.to_string()))
            .cloned();
        if cached.is_some() {
            return cached;
        }
        let resolved = self.resolve_image_uncached(plugin_id, path);
        if let Some(resolved) = &resolved {
            let mut cache = lock_write(&self.handles.image_cache);
            // 上限防插件用不同写法引用同一个文件把表撑大
            if cache.len() >= 4096 {
                cache.clear();
            }
            cache.insert((plugin_id.to_string(), path.to_string()), resolved.clone());
        }
        resolved
    }

    fn resolve_image_uncached(&self, plugin_id: &str, path: &str) -> Option<PathBuf> {
        let sandbox = lock_read(&self.handles.files_root)
            .clone()
            .map(|root| root.join(plugin_id));
        let candidate = match &sandbox {
            // 相对路径只是沙箱里的文件名：不允许目录分隔符和 ..
            Some(dir) if !Path::new(path).is_absolute() => {
                crate::files::FileStore::validate_name(path).ok()?;
                dir.join(path)
            }
            _ if !Path::new(path).is_absolute() => return None,
            _ => PathBuf::from(path),
        };
        let candidate = candidate.canonicalize().ok()?;
        let inside = |dir: &Path| {
            dir.canonicalize()
                .is_ok_and(|real| candidate.starts_with(&real))
        };
        let in_sandbox = sandbox.as_deref().is_some_and(inside);
        let in_roots = lock_read(&self.handles.image_roots)
            .iter()
            .any(|root| inside(root));
        (in_sandbox || in_roots).then_some(candidate)
    }

    /// 插件当前生效的权限：清单申请的，减去授权集没给的。插件未加载返回
    /// None。
    pub fn plugin_permissions(&self, plugin_id: &str) -> Option<HashSet<String>> {
        let slot = self.slot(plugin_id)?;
        let denied = lock(&slot.exec).denied.clone();
        let mut permissions = slot.manifest.permission_set();
        permissions.retain(|p| !denied.contains(p));
        Some(permissions)
    }

    /// 注册 file_copy 导出通道处理器（目标合法性完全由宿主负责，见
    /// [`crate::files::FileExportFn`]）。不注册 = 插件的 file_copy 函数不
    /// 存在（导出面收口）；第一次注册后，已加载的、申请了 `files` 权限的
    /// 插件重建引擎并重新初始化。
    pub fn set_file_export_handler(&self, handler: crate::files::FileExportFn) {
        let first = lock_write(&self.handles.file_export)
            .replace(handler)
            .is_none();
        if first {
            self.rebuild_engines("文件导出处理器", |m| {
                m.permissions.iter().any(|p| p == "files")
            });
        }
    }

    /// 注册引擎钩子：宿主在每个插件的引擎构建期拿到 `&mut Engine`，注册
    /// 自己的原生函数（见 [`crate::EngineHook`]）。按注册顺序逐个调用。
    /// 钩子只在引擎构建期跑，所以每加一个，已加载的插件重建引擎并重新
    /// 初始化（内存状态清空）。
    pub fn add_engine_hook(&self, hook: crate::host_api::EngineHook) {
        lock_write(&self.handles.engine_hooks).push(hook);
        self.rebuild_engines("引擎钩子", |_| true);
    }

    /// 注册一个外部 Rhai [`rhai::packages::Package`]（例如 `rhai_scraper::ScraperPackage`），
    /// 对所有插件引擎生效。底层经 [`Self::add_engine_hook`] 注册，加载之后
    /// 才注册的话已加载的插件会重建引擎。
    pub fn add_package<P>(&self, package: P)
    where
        P: rhai::packages::Package + Send + Sync + 'static,
    {
        self.add_engine_hook(Arc::new(move |engine, _ctx| {
            package.register_into_engine(engine);
        }));
    }

    /// 按权限门控注册外部 Rhai [`rhai::packages::Package`]：仅对声明并获授
    /// `permission` 的插件引擎注册。底层经 [`Self::add_engine_hook`] 注册，
    /// 加载之后才注册的话已加载的插件会重建引擎。
    pub fn add_package_gated<P>(&self, permission: impl Into<String>, package: P)
    where
        P: rhai::packages::Package + Send + Sync + 'static,
    {
        let permission = permission.into();
        self.add_engine_hook(Arc::new(move |engine, ctx| {
            if ctx.permissions.contains(&permission) {
                package.register_into_engine(engine);
            }
        }));
    }

    /// 宿主轮询：先回投进度事件（on_task_progress），再取回完成的
    /// 任务逐个回投插件 `on_task_done(task_id, 结果)`。
    /// 返回本轮 outcomes（宿主可据此展示状态）。单插件出错不影响其他。
    /// 什么时候调：有帧循环的宿主每帧调；没有的宿主用
    /// [`Self::set_task_wake_fn`] 等通知，醒来再调。
    pub fn poll_tasks(&self) -> Vec<crate::tasks::TaskOutcome> {
        self.recover_due_plugins();
        let _pump = lock(&self.pump);
        // 进度先于完成回投：同一任务的 frac 时间线不被完成事件插队。
        // 缺 on_task_progress / 插件未启用时**静默丢弃**——与 on_task_done
        // 缺失即告警的策略刻意不同：进度一个任务可推几十次，告警会把
        // 日志刷爆；且没实现该回调多半是「我不关心进度」，不是作者失误。
        for p in self.handles.tasks.board.drain_progress() {
            let Some(slot) = self.slot(&p.plugin_id) else {
                continue;
            };
            if !self.ready(&slot, "on_task_progress") {
                continue;
            }
            // payload: #{ task_id, tag, frac, msg }
            let payload = serde_json::json!({
                "task_id": p.task_id,
                "tag": p.tag,
                "frac": p.frac,
                "msg": p.msg,
            });
            let _ = self.call_in_slot(
                &slot,
                &p.plugin_id,
                Some("任务进度回投"),
                "on_task_progress",
                std::slice::from_ref(&payload),
            );
        }
        let outcomes = self.handles.tasks.drain();
        for o in &outcomes {
            let plugin_id = o.plugin_id.clone();
            let Some(slot) = self.slot(&plugin_id) else {
                push_log(
                    &self.handles,
                    &plugin_id,
                    LogLevel::Warn,
                    &format!("任务 {} 结果已丢弃（插件已卸载）", o.task_id),
                );
                continue;
            };
            // payload: #{ task_id, tag, ok, value | error }
            let mut payload = serde_json::Map::new();
            payload.insert("task_id".into(), serde_json::json!(o.task_id));
            payload.insert("tag".into(), serde_json::json!(o.tag));
            payload.insert("ok".into(), serde_json::json!(o.ok));
            payload.insert(if o.ok { "value" } else { "error" }.into(), o.value.clone());
            let args = [serde_json::Value::Object(payload)];
            if self.ready(&slot, "on_task_done") {
                let _ = self.call_in_slot(
                    &slot,
                    &plugin_id,
                    Some("任务结果回投"),
                    "on_task_done",
                    &args,
                );
            } else {
                // 静默丢弃会让脚本作者以为 task_run 没生效——留下可查的线索。
                push_log(
                    &self.handles,
                    &plugin_id,
                    LogLevel::Warn,
                    &format!(
                        "任务 {} 结果已丢弃（插件未启用或缺少 on_task_done）",
                        o.task_id
                    ),
                );
            }
        }
        outcomes
    }

    // ------------------------------------------------------------------
    // 调用路由
    // ------------------------------------------------------------------

    /// 按命令名路由调用（命令名全局唯一）。
    pub fn call_command(
        &self,
        name: &str,
        args: &[serde_json::Value],
    ) -> Result<serde_json::Value, PluginError> {
        let entry = lock_read(&self.handles.registry)
            .command(name)
            .cloned()
            .ok_or_else(|| PluginError::FnMissing(format!("命令 {name:?} 不存在")))?;
        let slot = self
            .slot(&entry.plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(entry.plugin_id.clone()))?;
        let site = format!("命令 {name:?}");
        self.call_in_slot(&slot, &entry.plugin_id, Some(&site), &entry.fn_name, args)
    }

    /// 直接调用指定插件的导出函数（渲染面板等桥接场景用；UI 层经此取
    /// 描述树）。state 非活跃或函数缺失都走统一错误 + 计入熔断。
    pub fn call_plugin_fn(
        &self,
        plugin_id: &str,
        fn_name: &str,
        args: &[serde_json::Value],
    ) -> Result<serde_json::Value, PluginError> {
        self.call_plugin_fn_with(plugin_id, fn_name, args, self.policy.call_timeout)
    }

    /// [`Self::call_plugin_fn`]，但用调用方给的墙钟时间片（None = 不限时）。
    /// 渲染这类跑在帧里的调用可以给比 `SandboxPolicy::call_timeout` 短得
    /// 多的预算，一个慢的渲染函数不至于卡住宿主一整片。
    pub fn call_plugin_fn_with(
        &self,
        plugin_id: &str,
        fn_name: &str,
        args: &[serde_json::Value],
        timeout: Option<std::time::Duration>,
    ) -> Result<serde_json::Value, PluginError> {
        let slot = self
            .slot(plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(plugin_id.to_string()))?;
        // 熔断等待恢复的插件放行：冷却到没到由执行锁里的恢复逻辑判定
        if *lock_read(&slot.state) != PluginState::Active && lock(&slot.exec).tripped_at.is_none() {
            return Err(PluginError::NotLoaded(format!("{plugin_id}（未启用）")));
        }
        if !lock(&slot.exec).has_fn(fn_name) {
            return Err(PluginError::FnMissing(format!(
                "插件 {plugin_id} 缺少函数 {fn_name:?}"
            )));
        }
        self.call_in_slot_bounded(&slot, plugin_id, None, fn_name, args, timeout)
    }

    /// 同 [`Self::call_plugin_fn_with`]，但这次调用归属 `site`：一个扩展点
    /// 的名字，如界面 id。带归属的调用出错只停这个扩展点，插件其余部分
    /// 照常；不带归属的出错按整个插件计。熔断中的扩展点不执行脚本，返回
    /// [`PluginError::Tripped`]。
    pub fn call_plugin_fn_at(
        &self,
        plugin_id: &str,
        site: &str,
        fn_name: &str,
        args: &[serde_json::Value],
        timeout: Option<std::time::Duration>,
    ) -> Result<serde_json::Value, PluginError> {
        let slot = self
            .slot(plugin_id)
            .ok_or_else(|| PluginError::NotLoaded(plugin_id.to_string()))?;
        self.call_in_slot_bounded(&slot, plugin_id, Some(site), fn_name, args, timeout)
    }

    /// 插件当前熔断中的扩展点：(归属, 熔断原因)，按归属名排序。
    pub fn tripped_sites(&self, plugin_id: &str) -> Vec<(String, String)> {
        let Some(slot) = self.slot(plugin_id) else {
            return Vec::new();
        };
        let mut sites: Vec<(String, String)> = lock(&slot.exec)
            .sites
            .iter()
            .filter(|(_, state)| state.tripped_at.is_some())
            .map(|(site, state)| (site.clone(), state.reason.clone()))
            .collect();
        sites.sort_by(|a, b| a.0.cmp(&b.0));
        sites
    }

    /// 清掉插件熔断中的扩展点，下一次调用照常执行。`site` 给了只清那
    /// 一个，否则全清。插件的状态、登记和内存状态都不动；默认的熔断策略
    /// 不自动恢复，宿主让用户「重试」时用它。插件不存在返回 false。
    pub fn clear_tripped(&self, plugin_id: &str, site: Option<&str>) -> bool {
        let Some(slot) = self.slot(plugin_id) else {
            return false;
        };
        let mut exec = lock(&slot.exec);
        match site {
            Some(site) => {
                exec.sites.remove(site);
            }
            None => exec.sites.clear(),
        }
        true
    }

    /// 事件钩子广播：按注册顺序调所有订阅者，单插件失败不影响其他。
    /// 定向事件（[`HookScope::Addressed`]，如 `ui_event`）不能经这里投递：
    /// 返回空并告警，改用 [`Self::call_hook_to`]。
    pub fn call_hook(&self, event: &str, payload: serde_json::Value) -> Vec<HookOutcome> {
        if self.hook_scope(event) == Some(HookScope::Addressed) {
            tracing::warn!(
                target: "pluginkit",
                event,
                "定向事件不能广播，已拒绝；改用 call_hook_to(plugin_id, …)"
            );
            return Vec::new();
        }
        self.call_hook_inner(event, payload, None)
    }

    /// 事件钩子定向投递：只调 `plugin_id` 为 `event` 登记的钩子，别的插件
    /// 收不到。只属于一个插件的事件（`ui_event`、`modal_closed`、
    /// `toast_action`、`config_changed`）走这里。插件未加载或未启用时
    /// 返回空。
    pub fn call_hook_to(
        &self,
        plugin_id: &str,
        event: &str,
        payload: serde_json::Value,
    ) -> Vec<HookOutcome> {
        self.call_hook_inner(event, payload, Some(plugin_id))
    }

    /// `target` 为 None 时投给全部订阅者，否则只投给该插件。
    fn call_hook_inner(
        &self,
        event: &str,
        payload: serde_json::Value,
        target: Option<&str>,
    ) -> Vec<HookOutcome> {
        let targets: Vec<(String, String)> = {
            let registry = lock_read(&self.handles.registry);
            registry
                .hooks_for(event)
                .into_iter()
                .filter(|h| target.is_none_or(|t| h.plugin_id == t))
                .map(|h| (h.plugin_id.clone(), h.fn_name.clone()))
                .collect()
        };
        let mut outcomes = Vec::new();
        for (plugin_id, fn_name) in targets {
            let Some(slot) = self.slot(&plugin_id) else {
                continue;
            };
            if *lock_read(&slot.state) != PluginState::Active {
                continue;
            }
            let site = format!("hook 事件 {event:?}");
            let result = self.call_in_slot(
                &slot,
                &plugin_id,
                Some(&site),
                &fn_name,
                std::slice::from_ref(&payload),
            );
            outcomes.push(HookOutcome { plugin_id, result });
        }
        outcomes
    }

    /// 影响引擎形态的登记变了：`affected` 认定的已加载插件重建引擎并
    /// 重新初始化（[`Self::restart`]，等同换授权集），登记不再对它们静默
    /// 不生效。调用方不能持着任何共享表的锁：重建要读那些表。
    fn rebuild_engines(&self, what: &str, affected: impl Fn(&PluginManifest) -> bool) {
        let ids: Vec<String> = lock_read(&self.plugins)
            .iter()
            .filter(|(_, slot)| affected(&slot.manifest))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            if let Err(e) = self.restart(&id) {
                tracing::warn!(
                    target: "pluginkit",
                    plugin = %id,
                    error = %e,
                    what,
                    "登记变化后重建引擎失败，插件留在禁用态"
                );
            }
        }
    }

    /// 取插件登记项（Arc 克隆，返回时不持表锁）。
    pub(crate) fn slot(&self, plugin_id: &str) -> Option<Arc<PluginSlot>> {
        lock_read(&self.plugins).get(plugin_id).cloned()
    }

    /// 插件活跃且定义了该回调（任务回投前的门）。状态锁在取执行锁之前
    /// 放掉——锁序是 执行锁 → 状态，反过来会与持执行锁写状态的卸载/熔断互锁。
    fn ready(&self, slot: &PluginSlot, fn_name: &str) -> bool {
        let active = *lock_read(&slot.state) == PluginState::Active;
        active && lock(&slot.exec).has_fn(fn_name)
    }

    /// 在插件的执行锁内调一个函数——宿主唯一的脚本执行入口。非活跃 →
    /// NotLoaded；出错计入熔断。`site` 是这次调用归属的扩展点，带归属的
    /// 出错只停它自己（见 [`Self::call_plugin_fn_at`]）。锁序：执行锁 →
    /// 共享表，不反向。
    fn call_in_slot(
        &self,
        slot: &PluginSlot,
        plugin_id: &str,
        site: Option<&str>,
        fn_name: &str,
        args: &[serde_json::Value],
    ) -> Result<serde_json::Value, PluginError> {
        self.call_in_slot_bounded(
            slot,
            plugin_id,
            site,
            fn_name,
            args,
            self.policy.call_timeout,
        )
    }

    /// [`Self::call_in_slot`]，但用调用方给的墙钟时间片（None = 不限时）。
    fn call_in_slot_bounded(
        &self,
        slot: &PluginSlot,
        plugin_id: &str,
        site: Option<&str>,
        fn_name: &str,
        args: &[serde_json::Value],
        timeout: Option<std::time::Duration>,
    ) -> Result<serde_json::Value, PluginError> {
        let queued = Instant::now();
        let mut exec = lock(&slot.exec);
        let waited = queued.elapsed();
        if *lock_read(&slot.state) != PluginState::Active {
            // 熔断冷却到期的插件在这里恢复，这次调用就是探测
            match self.try_recover(slot, plugin_id, &mut exec) {
                Recovery::Done(Err(e)) => return Err(e),
                Recovery::Done(Ok(())) => {}
                Recovery::NotApplicable | Recovery::Waiting => {
                    return Err(PluginError::NotLoaded(format!("{plugin_id}（未启用）")));
                }
            }
        }
        let policy = Arc::clone(&lock_read(&self.handles.breaker_policy));
        let mut call_site = CallSite {
            name: site.filter(|site| policy.isolate(plugin_id, site)),
            probe: false,
            policy,
        };
        if let Some(site) = call_site.name
            && let Some(state) = exec.sites.get(site)
            && state.tripped_at.is_some()
        {
            match call_site.policy.recover_after(plugin_id, state.trips) {
                // 熔断中的扩展点不执行脚本；冷却到期后的下一次调用是探测
                Some(cooldown) if state.tripped_at.is_some_and(|at| at.elapsed() >= cooldown) => {
                    call_site.probe = true;
                }
                _ => {
                    return Err(PluginError::Tripped {
                        target: site.to_string(),
                        reason: state.reason.clone(),
                    });
                }
            }
        }
        let started = Instant::now();
        let result = exec.call(&self.handles, &slot.manifest, timeout, fn_name, args);
        let result = self.enforce_state_budget(slot, plugin_id, &mut exec, fn_name, result);
        exec.stats.add_queue_time(fn_name, waited);
        if let Some(site) = site {
            exec.stats
                .record_site(site, started.elapsed(), waited, result.as_ref().err());
        }
        match &result {
            Ok(_) => {
                self.note_success(&mut exec);
                // 探测成功：这个扩展点的熔断簿记清零
                if let Some(site) = call_site.name
                    && exec
                        .sites
                        .get(site)
                        .is_some_and(|state| state.tripped_at.is_some())
                {
                    exec.sites.remove(site);
                }
            }
            Err(e) => self.record_error(slot, plugin_id, &mut exec, e, &call_site),
        }
        result
    }

    /// 调用后查内存状态：超过 `SandboxPolicy::max_state_bytes` 就清空状态
    /// 重新初始化，这次调用按 Limit 报错（调用方原持有该插件的执行锁）。
    /// 只报错不清理是不够的：之后的调用照样执行、照样往状态里写。
    fn enforce_state_budget(
        &self,
        slot: &PluginSlot,
        plugin_id: &str,
        exec: &mut LoadedPlugin,
        fn_name: &str,
        result: Result<serde_json::Value, PluginError>,
    ) -> Result<serde_json::Value, PluginError> {
        let limit = self.policy.max_state_bytes;
        if limit == 0 || !exec.state_exceeds(limit) {
            return result;
        }
        exec.stats.mark_failure(fn_name);
        push_log(
            &self.handles,
            plugin_id,
            LogLevel::Warn,
            &format!("内存状态超过上限 {limit} 字节，已清空并重新初始化"),
        );
        lock_write(&self.handles.registry).remove_plugin(plugin_id);
        let _ = self.reinit(plugin_id, slot, exec, "内存状态超限后重新初始化失败");
        Err(PluginError::Limit {
            kind: "state",
            detail: format!(
                "插件的内存状态超过上限 {limit} 字节（max_state_bytes），已清空并重新初始化"
            ),
        })
    }

    /// 一次成功调用：恢复后健康运行满一个熔断窗口，连续熔断的退避清零。
    /// 调用方持有该插件的执行锁。
    fn note_success(&self, exec: &mut LoadedPlugin) {
        if exec.breaker_trips > 0
            && exec.tripped_at.is_none()
            && exec
                .recovered_at
                .is_some_and(|t| t.elapsed() >= self.breaker.window)
        {
            exec.breaker_trips = 0;
            exec.recovered_at = None;
        }
    }

    /// 熔断：滑动窗口内运行错误达到阈值 → 自动禁用 + 事件。调用方持有
    /// 该插件的执行锁（错误环在执行态里）。带归属的调用只记到归属名下
    /// （[`Self::record_site_error`]）；内存状态超限不算某个扩展点的问题，
    /// 状态已经整个清空了，仍按插件计。
    fn record_error(
        &self,
        slot: &PluginSlot,
        plugin_id: &str,
        exec: &mut LoadedPlugin,
        err: &PluginError,
        call_site: &CallSite<'_>,
    ) {
        push_log(&self.handles, plugin_id, LogLevel::Error, &format!("{err}"));
        if !err.is_runtime_failure() {
            return;
        }
        // 详情页「上次错误」：记全文（含行号），加载/重载时清零
        exec.last_error = Some(err.to_string());
        if !call_site.policy.count(plugin_id, err) {
            return;
        }
        let state_overflow = matches!(err, PluginError::Limit { kind: "state", .. });
        if let Some(site) = call_site.name.filter(|_| !state_overflow) {
            self.record_site_error(plugin_id, site, call_site.probe, exec, err);
            return;
        }
        let now = Instant::now();
        exec.errors.push_back(now);
        while let Some(front) = exec.errors.front() {
            if now.duration_since(*front) > self.breaker.window {
                exec.errors.pop_front();
            } else {
                break;
            }
        }
        if exec.errors.len() >= self.breaker.max_errors {
            let reason = format!(
                "熔断：窗口 {:?} 内 {} 次运行错误（最近: {err}）",
                self.breaker.window,
                exec.errors.len()
            );
            notify_disabled(
                &self.handles,
                &slot.manifest,
                exec,
                self.policy.call_timeout,
                &reason,
            );
            lock_write(&self.handles.registry).remove_plugin(plugin_id);
            *lock_write(&slot.state) = PluginState::Disabled {
                reason: reason.clone(),
            };
            exec.errors.clear();
            exec.breaker_trips += 1;
            exec.tripped_at = Some(now);
            exec.recovered_at = None;
            self.recovery_pending.store(true, Ordering::Relaxed);
            push_log(
                &self.handles,
                plugin_id,
                LogLevel::Warn,
                &format!("插件已自动禁用: {reason}"),
            );
            self.push_event(HostEvent::AutoDisabled {
                plugin_id: plugin_id.to_string(),
                reason,
            });
        }
    }

    /// 带归属的调用出错：记到这个扩展点名下，窗口内达到阈值只停它自己。
    /// `probe` 表示这次是熔断冷却后的探测，探测失败直接重新熔断。
    /// 调用方持有该插件的执行锁。
    fn record_site_error(
        &self,
        plugin_id: &str,
        site: &str,
        probe: bool,
        exec: &mut LoadedPlugin,
        err: &PluginError,
    ) {
        let now = Instant::now();
        let state = exec.sites.entry(site.to_string()).or_default();
        if !probe {
            state.errors.push_back(now);
            while let Some(front) = state.errors.front() {
                if now.duration_since(*front) > self.breaker.window {
                    state.errors.pop_front();
                } else {
                    break;
                }
            }
            if state.errors.len() < self.breaker.max_errors {
                return;
            }
        }
        let reason = if probe {
            format!("熔断冷却后的探测又出错（最近: {err}）")
        } else {
            format!(
                "窗口 {:?} 内 {} 次运行错误（最近: {err}）",
                self.breaker.window,
                state.errors.len()
            )
        };
        state.errors.clear();
        state.trips += 1;
        state.tripped_at = Some(now);
        state.reason = reason.clone();
        push_log(
            &self.handles,
            plugin_id,
            LogLevel::Warn,
            &format!("{site} 已熔断，不再执行；插件的其余部分照常。{reason}"),
        );
        self.push_event(HostEvent::SiteTripped {
            plugin_id: plugin_id.to_string(),
            site: site.to_string(),
            reason,
        });
    }

    /// 熔断冷却到期的插件自动恢复（调用方持执行锁，且已确认它未启用）。
    /// 恢复 = 从头初始化（顶层、plugin_init、plugin_enable）重新登记扩展
    /// 点；探测失败时冷却重新计时，错误返回给触发这次恢复的调用。
    fn try_recover(&self, slot: &PluginSlot, plugin_id: &str, exec: &mut LoadedPlugin) -> Recovery {
        let Some(tripped_at) = exec.tripped_at else {
            return Recovery::NotApplicable;
        };
        let policy = Arc::clone(&lock_read(&self.handles.breaker_policy));
        let Some(cooldown) = policy.recover_after(plugin_id, exec.breaker_trips) else {
            return Recovery::NotApplicable;
        };
        if tripped_at.elapsed() < cooldown {
            return Recovery::Waiting;
        }
        let result = exec
            .reset_scope()
            .and_then(|()| self.run_init(exec, &slot.manifest))
            .and_then(|()| self.run_enable(exec, &slot.manifest));
        match &result {
            Ok(()) => {
                exec.tripped_at = None;
                exec.recovered_at = Some(Instant::now());
                *lock_write(&slot.state) = PluginState::Active;
                push_log(
                    &self.handles,
                    plugin_id,
                    LogLevel::Info,
                    &format!(
                        "熔断冷却结束，插件自动恢复（第 {} 次熔断后的探测）",
                        exec.breaker_trips
                    ),
                );
                self.push_event(HostEvent::Enabled {
                    plugin_id: plugin_id.to_string(),
                });
            }
            Err(e) => {
                exec.tripped_at = Some(Instant::now());
                push_log(
                    &self.handles,
                    plugin_id,
                    LogLevel::Warn,
                    &format!("熔断后的恢复探测失败，继续冷却: {e}"),
                );
            }
        }
        Recovery::Done(result)
    }

    /// 给熔断等待中的插件做恢复检查（`poll_tasks` 每次调用时跑）。没有
    /// 待恢复的插件时 O(1)。调用插件时也会检查，所以没有帧循环、不泵
    /// 任务的宿主一样能恢复——只要之后还有调用到达。
    fn recover_due_plugins(&self) {
        if !self.recovery_pending.load(Ordering::Relaxed) {
            return;
        }
        // 先取出全部登记项再逐个取执行锁：恢复要跑脚本，不能持插件表锁
        let slots: Vec<(String, Arc<PluginSlot>)> = lock_read(&self.plugins)
            .iter()
            .map(|(id, slot)| (id.clone(), Arc::clone(slot)))
            .collect();
        let mut waiting = false;
        for (plugin_id, slot) in slots {
            let mut exec = lock(&slot.exec);
            if exec.tripped_at.is_some()
                && matches!(
                    self.try_recover(&slot, &plugin_id, &mut exec),
                    Recovery::Waiting
                )
            {
                waiting = true;
            }
        }
        self.recovery_pending.store(waiting, Ordering::Relaxed);
    }

    fn push_event(&self, event: HostEvent) {
        lock(&self.events).push(event);
        self.wake_events();
    }

    fn wake_events(&self) {
        let wake = lock_read(&self.event_wake).clone();
        if let Some(wake) = wake {
            wake();
        }
    }

    // ------------------------------------------------------------------
    // 查询
    // ------------------------------------------------------------------

    pub fn registry_snapshot(&self) -> Registry {
        lock_read(&self.handles.registry).clone()
    }

    // ---- 定向查询（UI 帧路径用：只拷需要的那一类，不整克隆注册表）----

    /// 当前全部面板声明。
    pub fn panels(&self) -> Vec<crate::registry::PanelEntry> {
        lock_read(&self.handles.registry).panels().to_vec()
    }

    /// 按 id 查弹窗声明（打开前校验 + 拿标题）。
    pub fn modal_of(&self, modal_id: &str) -> Option<crate::registry::ModalEntry> {
        lock_read(&self.handles.registry)
            .modals()
            .iter()
            .find(|m| m.id == modal_id)
            .cloned()
    }

    /// 按 id 查平铺页面声明（打开前校验 + 拿标题）。
    pub fn page_of(&self, page_id: &str) -> Option<crate::registry::PageEntry> {
        lock_read(&self.handles.registry)
            .pages()
            .iter()
            .find(|p| p.id == page_id)
            .cloned()
    }

    /// 当前全部平铺页面声明。
    pub fn pages(&self) -> Vec<crate::registry::PageEntry> {
        lock_read(&self.handles.registry).pages().to_vec()
    }

    /// 菜单/托盘条目（`tray=false` 菜单 / `tray=true` 托盘）。
    pub fn menus(&self, tray: bool) -> Vec<crate::registry::MenuEntry> {
        lock_read(&self.handles.registry)
            .menus()
            .iter()
            .filter(|m| m.tray == tray)
            .cloned()
            .collect()
    }

    /// 上下文菜单条目（右键菜单、卡片菜单）。
    pub fn context_menus(&self) -> Vec<crate::registry::ContextMenuEntry> {
        lock_read(&self.handles.registry).context_menus().to_vec()
    }

    /// 某事件钩子的目标列表（按注册顺序）。
    pub fn hook_targets(&self, event: &str) -> Vec<(String, String)> {
        lock_read(&self.handles.registry)
            .hooks_for(event)
            .into_iter()
            .map(|h| (h.plugin_id.clone(), h.fn_name.clone()))
            .collect()
    }

    pub fn plugin_ids(&self) -> Vec<String> {
        lock_read(&self.plugins).keys().cloned().collect()
    }

    /// 插件 manifest（管理面板展示用）。
    pub fn manifest_of(&self, plugin_id: &str) -> Option<Arc<PluginManifest>> {
        self.slot(plugin_id).map(|s| Arc::clone(&s.manifest))
    }

    pub fn plugin_state(&self, plugin_id: &str) -> Option<PluginState> {
        self.slot(plugin_id).map(|s| lock_read(&s.state).clone())
    }

    /// 环里的日志（不取走）。环满时淘汰持有条目最多的插件的最早一条，
    /// 所以话多的插件不会把别的插件的日志挤掉。
    pub fn drain_logs(&self) -> Vec<crate::plugin::LogEntry> {
        lock(&self.handles.logs).entries.iter().cloned().collect()
    }

    /// 取走全部日志（宿主落盘用；取走后环清空）。
    pub fn take_logs(&self) -> Vec<crate::plugin::LogEntry> {
        std::mem::take(&mut *lock(&self.handles.logs))
            .entries
            .into_iter()
            .collect()
    }

    pub fn clear_logs(&self) {
        *lock(&self.handles.logs) = LogRing::default();
    }

    /// 宿主侧代记一条插件日志（插件日志面板与落盘与脚本 log_* 同通道）。
    /// 供脚本错误没有插件侧出口的场景用——典型是渲染回调抛错：错误只
    /// 显示在页面上，插件作者无法从日志面板定位。渲染层在把错误显示给
    /// 用户的同时调这里，两条通道都有据可查。
    pub fn log_plugin(&self, plugin_id: &str, level: crate::plugin::LogLevel, message: &str) {
        crate::plugin::push_log(&self.handles, plugin_id, level, message);
    }

    pub fn drain_events(&self) -> Vec<HostEvent> {
        std::mem::take(&mut *lock(&self.events))
    }

    /// 事件队列的唤醒回调：设了之后每入队一个 [`HostEvent`] 就调一次，
    /// 宿主不必定时轮询 [`Self::drain_events`]。`None` 取消。装上时队列里
    /// 已有积压就补发一次。
    ///
    /// 回调在产生事件的线程上同步调用，这时可能正持着该插件的执行锁
    /// （熔断事件在记录错误时发出）。只做「通知宿主去取」的事：往宿主的
    /// 调度器发个信号，由宿主的线程去 `drain_events`。回调里不要再调
    /// 插件。它和 `drain_events` 的结果不是一一对应：别的线程可能已经
    /// 取走了——醒来后空取是正常。
    pub fn set_event_wake_fn(&self, wake: Option<HostWakeFn>) {
        *lock_write(&self.event_wake) = wake;
        if !lock(&self.events).is_empty() {
            self.wake_events();
        }
    }

    /// 插件的调用统计，按函数名分组（宿主调用的函数和跑过的生命周期
    /// 钩子），带归属的调用另外按扩展点分组（[`PluginStats::sites`]）。
    /// 未启用、被熔断挡掉而没执行脚本的调用不计。装载和热重载之后从头
    /// 计，`enable` 和换授权集不清零。插件未加载返回 None。
    pub fn call_stats(&self, plugin_id: &str) -> Option<PluginStats> {
        self.slot(plugin_id).map(|s| s.stats.snapshot())
    }

    // ------------------------------------------------------------------
    // devtools：详情页错误/熔断/存储检查器（PRD plugin-devtools P2）
    // ------------------------------------------------------------------

    /// 插件最近一次运行错误全文（含 rhai 行号；加载/重载后清空）。
    pub fn last_error_of(&self, plugin_id: &str) -> Option<String> {
        self.slot(plugin_id)
            .and_then(|s| lock(&s.exec).last_error.clone())
    }

    /// 熔断滑动窗口内的错误计数（与 [`BreakerConfig::max_errors`] 对照展示）。
    /// 带归属的调用记在各自的扩展点名下，这里把它们的窗口内计数也加
    /// 进来；单个扩展点离阈值还有多远看 [`Self::site_error_count`]。
    pub fn error_count_of(&self, plugin_id: &str) -> usize {
        let Some(slot) = self.slot(plugin_id) else {
            return 0;
        };
        let exec = lock(&slot.exec);
        exec.errors.len()
            + exec
                .sites
                .values()
                .map(|state| self.in_window(state))
                .sum::<usize>()
    }

    /// 某个扩展点在熔断滑动窗口内的错误计数；没有记录返回 0。
    pub fn site_error_count(&self, plugin_id: &str, site: &str) -> usize {
        let Some(slot) = self.slot(plugin_id) else {
            return 0;
        };
        let exec = lock(&slot.exec);
        exec.sites
            .get(site)
            .map(|state| self.in_window(state))
            .unwrap_or(0)
    }

    fn in_window(&self, state: &crate::plugin::SiteBreaker) -> usize {
        let now = Instant::now();
        state
            .errors
            .iter()
            .filter(|at| now.duration_since(**at) <= self.breaker.window)
            .count()
    }

    /// 熔断阈值（UI 拼进度展示用）。
    pub fn breaker_max_errors(&self) -> usize {
        self.breaker.max_errors
    }
}
