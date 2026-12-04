//! # pluginkit —— 通用应用插件核心（Rhai）
//!
//! 独立于任何 GUI 框架：插件加载/卸载/热重载、扩展点注册表、沙箱策略、
//! 错误熔断。gpui 绑定在 `pluginkit-gpui`。
//!
//! 架构约定：
//! - 脚本不持有宿主句柄：扩展点经 `register_*` 声明，数据走 JSON ↔ Dynamic；
//! - 权限 = 引擎构建期 gating：manifest 没申请的权限，对应宿主函数不存在；
//! - 沙箱：资源限额 + 墙钟时间片 + 模块封锁 + eval 禁用；
//! - 熔断：滑动窗口内运行错误达阈值自动禁用插件，宿主永不因脚本崩溃。
//! - hook 事件分广播与定向（[`HookScope`]）：`ui_event` 这类只属于一个
//!   插件的事件经 [`PluginHost::call_hook_to`] 投给归属插件，不广播。
//! - 宿主扩展：`host_call` 处理器（同步 JSON 查询）、`TaskRunner`（后台
//!   任务）、[`EngineHook`]（注册原生函数）、自定义权限与扩展点种类
//!   （`register_permission` / `register_extension_kind`，脚本侧
//!   `register_extension`）、存储后端（`PluginHost::with_storage`）、密钥
//!   保管后端（[`PluginHost::set_secret_store`]）。影响引擎形态的登记
//!   最好在加载插件之前做；之后才做的，已加载的插件会重建引擎。宿主自己的权限写在宿主描述文件
//!   `pluginkit-host.toml`（[`HostDescriptor`]）里：运行期登记、静态工具
//!   校验读的是同一份。
//! - 清单：一个插件目录里放 `plugin.kdl`（[`PluginManifest::parse_kdl`]），
//!   或兼容写法 `plugin.toml`，字段同名同义，只能有其中一个。
//! - 任务回投：有帧循环的宿主每帧 `poll_tasks`；没有的设 [`TaskWakeFn`]，
//!   结果入队即被通知。
//! - 生命周期钩子都是可选的脚本函数：`plugin_init`（装载和热重载时的
//!   一次性初始化）、`plugin_enable`（每次激活，扩展点登记写在这里；定义了
//!   它的插件手动停用再启用时保留内存状态）、`plugin_disable`、
//!   `plugin_shutdown`、`plugin_migrate`。热重载（`reload_script`、
//!   `reload_from_dir`）把旧的内存状态回填进新实例。
//! - 可观测性：每次脚本调用一个 tracing span（`pluginkit.call`，DEBUG），
//!   [`PluginHost::call_stats`] 按函数给出调用次数、错误数和耗时，
//!   [`PluginError::code`] 是稳定的机器可读错误码；装载事件入队即经
//!   [`HostWakeFn`] 通知。
//!
//! 线程模型：`PluginHost` 是 `Send + Sync`，全部方法 `&self`，可经 `Arc`
//! 跨线程共享。插件间并行、插件内串行（每插件一把执行锁）。rhai 是同步
//! 解释器，一次调用最长 `SandboxPolicy::call_timeout`——异步宿主请把调用
//! 放到阻塞线程池上。
//!
//! ```no_run
//! use pluginkit::{PluginHost, SandboxPolicy, BreakerConfig};
//!
//! let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
//! host.load_source_kdl(
//!     r#"id "hello"
//!        name "Hello"
//!        version "0.1.0"
//!        api_version 1
//!        permissions "commands""#,
//!     r#"fn plugin_init() { register_command("hi", "say_hi"); }
//!        fn say_hi() { "你好"; }"#,
//! ).unwrap();
//! let v = host.call_command("hi", &[]).unwrap();
//! assert_eq!(v, serde_json::json!("你好"));
//! ```
//!
//! （完整可跑示例见 tests/ 与 example app。）

pub mod capabilities;
pub mod config;
pub mod error;
pub mod files;
pub mod handlers;
pub mod host;
pub mod host_api;
pub mod host_descriptor;
pub mod install;
pub mod json;
pub mod manifest;
mod manifest_kdl;
pub mod net;
pub mod pack;
pub mod plugin;
pub mod policy;
pub mod registry;
pub mod schema;
pub mod sign;
pub mod stdlib;
pub mod storage;
pub mod tasks;

pub use capabilities::HostPermission;
pub use config::SecretStore;
pub use error::PluginError;
pub use files::{FileExportFn, FileStore};
pub use handlers::HostHandlerFn;
pub use host::{HookOutcome, HostEvent, HostWakeFn, PluginHost};
pub use host_api::{EngineCtx, EngineHook, api_surface};
pub use host_descriptor::{
    ExtensionKindDecl, HOST_DESCRIPTOR_FILE, HookEvent, HostDescriptor, HostHandler, TaskKind,
    UiNodeDecl,
};
pub use install::{InstallLimits, InstallOptions, sweep_install_leftovers};
pub use manifest::{
    ConfigItem, ConfigType, MANIFEST_FILE, MANIFEST_FILES, MANIFEST_KDL_FILE, ManifestFormat,
    PLUGIN_API_VERSION, PermissionDiff, PluginManifest, permission_diff,
};
#[cfg(feature = "http")]
pub use net::{HttpTaskRunner, HttpxPolicy};
pub use plugin::HookScope;
pub use plugin::UiDelegate;
pub use plugin::builtin_hook_events;
pub use plugin::script_err;
pub use plugin::{CallStats, LogEntry, LogLevel, PluginState, PluginStats, ToastAction};
pub use policy::{
    BreakerConfig, BreakerPolicy, DefaultBreakerPolicy, ExponentialRecovery, SandboxPolicy,
};
pub use registry::{
    CommandEntry, ContextMenuEntry, ExtensionEntry, ExtensionKind, HookEntry, MenuEntry,
    ModalEntry, PageEntry, PanelEntry, Registry,
};
pub use stdlib::crc32;
pub use storage::{
    JsonFileStore, MemoryStore, PluginStorageError, RedbStore, SharedStorage, StorageStore,
};
pub use tasks::{
    ProgressEvent, TaskCancel, TaskExecutor, TaskOutcome, TaskRunner, TaskWakeFn, ThreadExecutor,
};
