//! 沙箱策略：宿主给插件脚本的全部资源限额与封锁项。
//!
//! 原则（对应 Rhai Book "Safety and Protection"）：
//! - 引擎默认零能力，文件/网络只有宿主显式 `register_fn` 才存在；
//! - 绝不开启 `unchecked` / `internals` feature（编译期锁死，见 Cargo.toml）；
//! - 所有资源限额可配，默认值按"UI 回调必须毫秒级"设定。

use std::time::Duration;

use crate::error::PluginError;

/// 模块解析封锁 + eval 禁用 + 资源限额。
#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    /// 单次脚本调用的最大操作数（防死循环烧 CPU）。
    pub max_operations: u64,
    /// 最大递归/调用深度。
    pub max_call_levels: usize,
    /// 单个字符串最大字节数（防内存膨胀）。
    pub max_string_size: usize,
    /// 数组最大长度。
    pub max_array_size: usize,
    /// object map 最大条目数。
    pub max_map_size: usize,
    /// 表达式嵌套深度（解析器爆栈防护）。UI 描述树字面量天然较深
    /// （vstack>children>hstack>…），rhai 出厂默认的函数体深度（16/32）
    /// 不够用，给到 64（这只限制解析深度，不是运行时资源）。
    pub max_expr_depth: usize,
    /// 单次调用墙钟时间片；超时由 on_progress 中止。None = 不限时（不推荐）。
    pub call_timeout: Option<Duration>,
    /// 禁用的关键字/符号（默认禁 eval）。
    pub disabled_symbols: Vec<String>,
    /// 模块 import 一律封锁（DummyModuleResolver）。
    pub block_modules: bool,
    /// 单插件 storage 键数上限。storage 落在宿主侧 HashMap，引擎限额
    /// 管不到，这里单独设防（防失控插件塞爆内存/持久化文件）。
    pub max_storage_keys: usize,
    /// 单个 storage 值序列化后的字节上限。
    pub max_storage_value_size: usize,
    /// 单插件跨调用保留的内存状态（顶层变量）的估算字节数上限。单个值
    /// 的大小限额管不到累积：每次调用往同一个变量追加一点，跨调用就没有
    /// 上限了。超过后这次调用报 Limit 错误，插件的状态清空并重新初始化。
    /// 每次调用结束都量一遍，耗时与状态大小成正比（约 6ns 一个元素）。
    /// 0 = 不限。
    pub max_state_bytes: usize,
    /// 单插件沙箱文件数上限（files 能力域，[`crate::files`]）。文件落盘
    /// 不占宿主内存，但失控插件能把 inode/磁盘塞满，同 storage 配额哲学。
    pub max_file_count: usize,
    /// 沙箱单个文件字节上限（一次下载产物、一张封面的量级）。
    pub max_file_bytes: usize,
    /// 沙箱目录文件总字节上限（单文件限额的兜底防线）。
    pub max_files_total_bytes: usize,
    /// 单插件未回投任务数上限（提交点同步报错）。默认一任务一线程，
    /// 没有上限时循环 task_run 就是循环建线程。默认值只兜住失控插件；
    /// 批量抓取类插件 pending 数长期偏高时由宿主调高。
    pub max_pending_tasks_per_plugin: usize,
    /// HTTP 任务的出站策略（[`crate::net::HttpTaskRunner`] 用）。
    /// 申请了 `net` 权限的插件经 `task_run("http", …)` 走出这道策略；
    /// 默认不限主机但限额完备，嵌入方可收紧白名单。
    pub net_http: rhai_httpx::HttpxPolicy,
    /// 强制 ed25519 验签：开启后，所有从磁盘目录装载的入口
    /// （`load_dir` / `load_manifest` / `reload_from_dir`，以及 `install_zip`
    /// 的 staging 验签）对无签名（缺 plugin.sig）或验签失败的插件一律
    /// 拒绝；`reload_script`（内存源码热重载，无签名可验）直接拒绝。
    /// 不受本开关影响：`install_zip_signed`（恒验签）与内存装载
    /// `load_source`（宿主自供代码）。下发可信公钥前不要开启。
    /// 运行期可经 [`crate::PluginHost::set_require_signed`] 切换（宿主的
    /// 开发开关）；切换只影响之后的装载，已加载的插件不动。
    pub require_signed: bool,
    /// 可信签发公钥表（hex，32 字节，`pluginkit-build keygen` 生成）。
    pub trusted_signing_keys: Vec<String>,
}

impl Default for SandboxPolicy {
    fn default() -> Self {
        Self {
            max_operations: 1_000_000,
            max_call_levels: 64,
            max_string_size: 1_000_000,
            max_array_size: 100_000,
            max_map_size: 100_000,
            max_expr_depth: 64,
            call_timeout: Some(Duration::from_millis(500)),
            disabled_symbols: vec!["eval".into()],
            block_modules: true,
            max_storage_keys: 1_000,
            max_storage_value_size: 64 * 1024,
            max_state_bytes: 1024 * 1024,
            // 沙箱文件配额：封面/缓存类插件的合理量级（200 个文件、
            // 单文件 20MB、总量 200MB），宿主可按场景收紧或放宽。
            max_file_count: 200,
            max_file_bytes: 20 * 1024 * 1024,
            max_files_total_bytes: 200 * 1024 * 1024,
            max_pending_tasks_per_plugin: 1_024,
            // 插件 HTTP 任务全局礼貌限速：批量抓取（缩略图墙、刮削器）
            // 无间隔会触发目标站限流（实测 lexaloffle 突发后 20s+/请求）。
            net_http: rhai_httpx::HttpxPolicy::default().with_min_interval_ms(250),
            // 默认不强制签名：开发期源码插件目录无 plugin.sig 是常态。
            // 分发渠道上线（尤其 grain 模式）时由嵌入方开启。
            require_signed: false,
            trusted_signing_keys: Vec::new(),
        }
    }
}

/// 运行期错误熔断：滑动窗口内连续错误达到阈值自动禁用插件。哪些错误
/// 计入、熔断后要不要自动恢复由 [`BreakerPolicy`] 决定
/// （`PluginHost::set_breaker_policy`）。
#[derive(Debug, Clone)]
pub struct BreakerConfig {
    pub max_errors: usize,
    pub window: Duration,
}

/// 熔断策略：宿主可覆盖「哪些错误计入」和「熔断后是否自动恢复」。
/// 不安装就是 [`DefaultBreakerPolicy`]。
pub trait BreakerPolicy: Send + Sync {
    /// 这次运行错误是否计入熔断。不计入的错误照常进日志和 `last_error`，
    /// 只是不占熔断名额。
    fn count(&self, plugin_id: &str, error: &PluginError) -> bool {
        let _ = (plugin_id, error);
        true
    }

    /// 出错的调用归属某个扩展点（命令、界面、hook 事件）时，是只停这个
    /// 扩展点（true），还是按整个插件计（false）。缺省只停扩展点，所以
    /// 一个渲染函数连错不会连累插件的其他功能。返回 false 时这些错误
    /// 进插件级的计数。
    ///
    /// 内存状态超限不受它影响，一律按插件计。
    fn isolate(&self, plugin_id: &str, site: &str) -> bool {
        let _ = (plugin_id, site);
        true
    }

    /// 熔断后多久自动恢复（半开）：冷却结束后插件重新初始化并回到活跃，
    /// 之后的调用就是探测，再错重新熔断。`trips` 是连续熔断次数。返回
    /// None 表示不自动恢复，只能等宿主手动 `enable`。
    fn recover_after(&self, plugin_id: &str, trips: u32) -> Option<Duration> {
        let _ = (plugin_id, trips);
        None
    }
}

/// 默认行为：全部运行期错误计入，熔断后不自动恢复。
#[derive(Debug, Clone, Copy, Default)]
pub struct DefaultBreakerPolicy;

impl BreakerPolicy for DefaultBreakerPolicy {}

/// 熔断后自动恢复，冷却时间随连续熔断次数翻倍：`base`、`2 × base`、
/// `4 × base`……上限 `max`（缺省 64 倍）。插件健康运行满一个熔断窗口后
/// 退避清零。冷却是否到期在每次调用插件和 `poll_tasks` 时检查。
#[derive(Debug, Clone, Copy)]
pub struct ExponentialRecovery {
    pub base: Duration,
    pub max: Duration,
}

impl ExponentialRecovery {
    pub fn new(base: Duration) -> Self {
        Self {
            max: base.saturating_mul(64),
            base,
        }
    }
}

impl BreakerPolicy for ExponentialRecovery {
    fn recover_after(&self, plugin_id: &str, trips: u32) -> Option<Duration> {
        let _ = plugin_id;
        let factor = 1u32 << trips.saturating_sub(1).min(16);
        Some(self.base.saturating_mul(factor).min(self.max))
    }
}

impl Default for BreakerConfig {
    fn default() -> Self {
        Self {
            max_errors: 5,
            window: Duration::from_secs(60),
        }
    }
}
