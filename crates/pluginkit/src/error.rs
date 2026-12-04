//! 插件错误模型：把 rhai 的 `EvalAltResult` 归类成语义化错误。

use std::path::PathBuf;
use thiserror::Error;

/// on_progress 超时中止时塞进 ErrorRuntime 的标记串，用于区分超时与普通运行错误。
pub(crate) const TIMEOUT_MARKER: &str = "pluginkit:call-timeout";

#[derive(Debug, Error)]
pub enum PluginError {
    #[error("manifest 解析失败: {0}")]
    Manifest(String),
    #[error("api_version 不兼容: 插件要求 {need}, 宿主最高支持 {have}")]
    ApiVersion { need: u32, have: u32 },
    /// 插件清单声明了面向的宿主（`host` / `min_host_version`），与当前宿主
    /// 在描述文件里声明的 id / 版本不符。装载和安装都拒绝。
    #[error("插件面向的宿主不符: 需要 {wanted}，当前宿主 {have}")]
    HostMismatch { wanted: String, have: String },
    #[error("脚本编译失败: {0}")]
    Compile(String),
    #[error("脚本运行错误: {0}")]
    Runtime(String),
    #[error("脚本执行超时（>{ms}ms），已中止")]
    Timeout { ms: u64 },
    #[error("超出资源限额[{kind}]: {detail}")]
    Limit { kind: &'static str, detail: String },
    #[error("缺少权限: {0}")]
    Permission(String),
    /// 签名校验被拒（加载 / 热重载 / 安装包验签）。`status` 恒为非 `Valid`
    /// 的拒绝原因——宿主按变体分情况出文案，不要去匹配错误字符串。
    #[error("签名校验未通过: {status}")]
    Signature {
        status: crate::sign::SignatureStatus,
    },
    #[error("插件函数缺失: {0}")]
    FnMissing(String),
    #[error("插件未加载: {0}")]
    NotLoaded(String),
    /// 扩展点（命令、界面、hook 事件）熔断中，这次调用没有执行脚本。
    /// 不是脚本错误，不计入熔断；`target` 是调用方给的归属名。
    #[error("已熔断，不再执行: {target}（{reason}）")]
    Tripped { target: String, reason: String },
    /// 覆盖安装的新版本落盘后装载失败。`restored` 为 None 表示旧版本已经
    /// 恢复：磁盘上的目录、运行中的插件、插件存储都是安装前的样子；有值
    /// 表示恢复旧版本也失败了，它是那一步的错误，这时磁盘上可能留着
    /// 新版本的残留。
    #[error(
        "新版本装载失败{}: {error}",
        if .restored.is_none() { "，已回滚到旧版本" } else { "，回滚旧版本也失败了" }
    )]
    UpdateFailed {
        error: Box<PluginError>,
        restored: Option<Box<PluginError>>,
    },
    #[error("IO 错误: {0}")]
    Io(#[from] std::io::Error),
    #[error("插件存储错误: {0}")]
    Storage(String),
    #[error("{path}: {msg}")]
    At {
        path: PathBuf,
        msg: Box<PluginError>,
    },
}

/// 把 rhai 位置信息格式化成人类可读后缀（调试定位用），格式与
/// `EvalAltResult`/`ParseError` 的 Display 一致：` (line L, position C)`。
/// `Position::NONE`（宿主函数报错等场景）返回空串，不添噪声。
pub(crate) fn position_suffix(pos: rhai::Position) -> String {
    if pos.is_none() {
        String::new()
    } else {
        format!(" ({pos})")
    }
}

impl PluginError {
    /// 把 `EvalAltResult` 归类：限额类单独成类，超时靠标记串识别，
    /// 其余一律 Runtime（保底不 panic、不漏）。调用方据此决定熔断计数。
    /// 注意：被解构的变体只取 payload/fn_name 会丢掉 rhai 的行号信息
    /// （Display 兜底路径反而自带 ` (line X, position Y)`），这里手动补齐。
    pub fn from_eval(err: Box<rhai::EvalAltResult>, timeout_ms: Option<u64>) -> Self {
        use rhai::EvalAltResult as E;
        match *err {
            E::ErrorTooManyOperations(..) => PluginError::Limit {
                kind: "operations",
                detail: err.to_string(),
            },
            E::ErrorDataTooLarge(..) => PluginError::Limit {
                kind: "data",
                detail: err.to_string(),
            },
            E::ErrorStackOverflow(..)
            | E::ErrorTooManyVariables(..)
            | E::ErrorTooManyModules(..) => PluginError::Limit {
                kind: "resource",
                detail: err.to_string(),
            },
            E::ErrorRuntime(value, p) => {
                let payload = value.to_string();
                if payload.contains(TIMEOUT_MARKER) {
                    PluginError::Timeout {
                        ms: timeout_ms.unwrap_or(0),
                    }
                } else {
                    // 宿主函数报的错（script_err）位置恒为 NONE；脚本自己
                    // throw 的错有真实行号——有就用，别吞。
                    PluginError::Runtime(format!("{payload}{}", position_suffix(p)))
                }
            }
            E::ErrorFunctionNotFound(fn_name, p) => {
                PluginError::FnMissing(format!("{fn_name}{}", position_suffix(p)))
            }
            // on_progress 中止的形态：ErrorTerminated(标记, pos)
            E::ErrorTerminated(value, p) => {
                let payload = value.to_string();
                if payload.contains(TIMEOUT_MARKER) {
                    PluginError::Timeout {
                        ms: timeout_ms.unwrap_or(0),
                    }
                } else {
                    PluginError::Runtime(format!("Script terminated{}", position_suffix(p)))
                }
            }
            _ => {
                // 其余变体走 Display——rhai 的 Display 自带 ` (line X, position Y)` 后缀
                PluginError::Runtime(err.to_string())
            }
        }
    }

    /// 稳定的机器可读错误码（日志、指标标签用），不要去匹配 Display 文案。
    /// 取值：`manifest`、`api_version`、`host_mismatch`、`compile`、`runtime`、`timeout`、
    /// `limit.operations` / `limit.data` / `limit.resource` / `limit.state`、
    /// `permission`、`signature`、`fn_missing`、`not_loaded`、`tripped`、
    /// `io`、`storage`。`At` 包装取内层的码。
    pub fn code(&self) -> &'static str {
        match self {
            PluginError::Manifest(_) => "manifest",
            PluginError::ApiVersion { .. } => "api_version",
            PluginError::HostMismatch { .. } => "host_mismatch",
            PluginError::Compile(_) => "compile",
            PluginError::Runtime(_) => "runtime",
            PluginError::Timeout { .. } => "timeout",
            PluginError::Limit { kind, .. } => match *kind {
                "operations" => "limit.operations",
                "data" => "limit.data",
                "resource" => "limit.resource",
                "state" => "limit.state",
                _ => "limit",
            },
            PluginError::Permission(_) => "permission",
            PluginError::Signature { .. } => "signature",
            PluginError::FnMissing(_) => "fn_missing",
            PluginError::NotLoaded(_) => "not_loaded",
            PluginError::Tripped { .. } => "tripped",
            PluginError::UpdateFailed { .. } => "update_failed",
            PluginError::Io(_) => "io",
            PluginError::Storage(_) => "storage",
            PluginError::At { msg, .. } => msg.code(),
        }
    }

    /// 熔断计数只认运行期错误；编译期错误在加载时就已经拦截。
    pub fn is_runtime_failure(&self) -> bool {
        matches!(
            self,
            PluginError::Runtime(_) | PluginError::Timeout { .. } | PluginError::Limit { .. }
        )
    }

    /// 签名拒绝原因：自身是 [`PluginError::Signature`]，或经
    /// `At { path, msg }` 包装（插件目录 / zip 路径在外层）——沿包装链
    /// 下钻。非签名类错误返回 `None`。
    pub fn signature_status(&self) -> Option<&crate::sign::SignatureStatus> {
        match self {
            PluginError::Signature { status } => Some(status),
            PluginError::At { msg, .. } => msg.signature_status(),
            _ => None,
        }
    }
}
