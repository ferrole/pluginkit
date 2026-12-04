//! 插件清单：`plugin.toml`，或 KDL 写法的 `plugin.kdl`（字段同名同义，
//! 见 [`PluginManifest::parse_kdl`]）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::PluginError;

/// 宿主插件 API 版本。插件 manifest 的 `api_version` 必须与之相等才能加载。
pub const PLUGIN_API_VERSION: u32 = 1;

/// 清单文件名（TOML 写法）。
pub const MANIFEST_FILE: &str = "plugin.toml";
/// 清单文件名（KDL 写法）。
pub const MANIFEST_KDL_FILE: &str = "plugin.kdl";
/// 全部清单文件名。同一份清单的两种写法，一个插件目录（或安装包）里只能
/// 有其中一个。
pub const MANIFEST_FILES: [&str; 2] = [MANIFEST_FILE, MANIFEST_KDL_FILE];

/// 清单的书写格式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManifestFormat {
    Toml,
    Kdl,
}

impl ManifestFormat {
    /// 按文件名判断（`plugin.toml` / `plugin.kdl`），不是清单文件名返回
    /// `None`。
    pub fn of(file_name: &str) -> Option<Self> {
        match file_name {
            MANIFEST_FILE => Some(Self::Toml),
            MANIFEST_KDL_FILE => Some(Self::Kdl),
            _ => None,
        }
    }

    /// 这种格式的清单文件名。
    pub fn file_name(self) -> &'static str {
        match self {
            Self::Toml => MANIFEST_FILE,
            Self::Kdl => MANIFEST_KDL_FILE,
        }
    }
}

/// 插件目录里的清单文件：`plugin.toml` 或 `plugin.kdl`。两个都在、或都
/// 不在，都报错。
pub fn manifest_path(dir: &Path) -> Result<PathBuf, PluginError> {
    let present: Vec<&str> = MANIFEST_FILES
        .iter()
        .copied()
        .filter(|name| dir.join(name).is_file())
        .collect();
    let [name] = present.as_slice()[..] else {
        return Err(match present.as_slice() {
            [] => PluginError::At {
                path: dir.join(MANIFEST_FILE),
                msg: Box::new(std::io::Error::from(std::io::ErrorKind::NotFound).into()),
            },
            _ => PluginError::At {
                path: dir.to_path_buf(),
                msg: Box::new(PluginError::Manifest(format!(
                    "{MANIFEST_FILE} 和 {MANIFEST_KDL_FILE} 只能有一个"
                ))),
            },
        });
    };
    Ok(dir.join(name))
}

/// 读插件目录里的清单并解析，错误带文件路径。不认领任何宿主清单段，
/// [`read_dir_manifest_with_sections`] 才认。
pub fn read_dir_manifest(dir: &Path) -> Result<(PathBuf, PluginManifest), PluginError> {
    read_dir_manifest_with_sections(dir, &[])
}

/// [`read_dir_manifest`]：`sections` 是宿主认领的顶层节点名
/// （[`PluginManifest::parse_kdl_with_sections`]）。
pub fn read_dir_manifest_with_sections(
    dir: &Path,
    sections: &[String],
) -> Result<(PathBuf, PluginManifest), PluginError> {
    let path = manifest_path(dir)?;
    let src = std::fs::read_to_string(&path).map_err(|e| PluginError::At {
        path: path.clone(),
        msg: Box::new(e.into()),
    })?;
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let manifest =
        PluginManifest::parse_named_with_sections(name, &src, sections).map_err(|e| {
            PluginError::At {
                path: path.clone(),
                msg: Box::new(e),
            }
        })?;
    Ok((path, manifest))
}

/// 插件分发形态（manifest `distribution` 字段）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Distribution {
    /// 入口是 rhai 源码（现状默认）。
    #[default]
    Source,
    /// 入口是 rhai grain 字节码（`.rgrn`）：源码不出作者机器，加载端
    /// 无需 parser/AST；调试/热重载能力降级。配合 `require_signed` 使用。
    Grain,
}

/// 配置项类型（manifest `[[config]]` 的 `type` 字段）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ConfigType {
    /// 布尔开关。
    Bool,
    /// 整数（可带 `min`/`max` 闭区间界）。
    Int,
    /// 浮点数（可带 `min`/`max`；TOML 里写整数字面量也收，按浮点解释）。
    Float,
    /// 任意字符串。
    #[default]
    String,
    /// 枚举：取值限定在 `options` 内。
    Enum,
    /// 密钥（API key、令牌）：按字符串读写，不能有默认值，设置界面按密码
    /// 框显示。值只经 [`crate::config::SecretStore`] 进出，宿主没注入时落在
    /// 插件 KV 存储的保留前缀 `sec.` 下。
    Secret,
}

/// 单个配置项声明（manifest `[[config]]`）。声明即文档：宿主据此做
/// 类型/范围校验、渲染设置界面、给未写入的键回默认值。脚本侧经
/// `config_get`/`config_set`/`config_all`/`config_reset` 读写（需申请
/// `config` 权限）。
///
/// ```toml
/// [[config]]
/// key = "columns"
/// type = "int"
/// default = 6
/// min = 1
/// max = 12
/// label = "每行磁贴数"
/// description = "封面网格的列数"
/// ```
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConfigItem {
    /// 配置键（脚本与宿主设置界面共用；合法字符同插件 id 但下划线分隔：
    /// 小写字母/数字/`_`）。
    pub key: String,
    /// 值类型。缺省按 `string` 处理。
    #[serde(rename = "type", default)]
    pub kind: ConfigType,
    /// 默认值（类型必须与 `type` 匹配；`enum` 时必须 ∈ `options`）。
    pub default: toml::Value,
    /// 展示名（设置界面用；空时回退用 `key`）。
    #[serde(default)]
    pub label: String,
    /// 一句话说明（设置界面副标题/悬浮提示）。
    #[serde(default)]
    pub description: String,
    /// 数值下界（含），仅 `int`/`float` 有效。
    #[serde(default)]
    pub min: Option<f64>,
    /// 数值上界（含），仅 `int`/`float` 有效。
    #[serde(default)]
    pub max: Option<f64>,
    /// 枚举候选（`type = "enum"` 时必填且非空，候选不重复）。
    #[serde(default)]
    pub options: Vec<String>,
}

impl ConfigItem {
    /// 这一项是不是密钥。
    pub fn is_secret(&self) -> bool {
        self.kind == ConfigType::Secret
    }
}

/// 配置键合法字符：小写字母/数字/`_`（与插件 id 的差别是不收 `-`，
/// 便于脚本里 `config.all.key` 式点路径留出空间）。
fn valid_config_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
}

/// 声明清单校验：键合法且唯一、类型/默认值/界互相自洽。清单错误在
/// 加载期拦截（load_source/load_dir 都走 [`PluginManifest::validate`]），
/// 别等到运行期 config_set 才报。
fn validate_config(items: &[ConfigItem]) -> Result<(), PluginError> {
    let mut seen = std::collections::HashSet::new();
    for it in items {
        if !valid_config_key(&it.key) {
            return Err(PluginError::Manifest(format!(
                "config key {:?} 非法（需小写字母/数字/_，≤64 字符）",
                it.key
            )));
        }
        if !seen.insert(it.key.clone()) {
            return Err(PluginError::Manifest(format!(
                "config key {:?} 重复声明",
                it.key
            )));
        }
        if let (Some(min), Some(max)) = (it.min, it.max)
            && min > max
        {
            return Err(PluginError::Manifest(format!(
                "config key {:?}: min ({min}) > max ({max})",
                it.key
            )));
        }
        match it.kind {
            ConfigType::Secret => {
                if it.default.as_str().is_none_or(|d| !d.is_empty()) {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: type=secret 不能有默认值（清单随插件分发，密钥只能由用户填）",
                        it.key
                    )));
                }
            }
            ConfigType::Bool => {
                if it.default.as_bool().is_none() {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: type=bool 但 default 不是布尔",
                        it.key
                    )));
                }
            }
            ConfigType::Int => {
                let d = it.default.as_integer().ok_or_else(|| {
                    PluginError::Manifest(format!(
                        "config key {:?}: type=int 但 default 不是整数",
                        it.key
                    ))
                })?;
                if let Some(min) = it.min
                    && (d as f64) < min
                {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: default {d} < min {min}",
                        it.key
                    )));
                }
                if let Some(max) = it.max
                    && (d as f64) > max
                {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: default {d} > max {max}",
                        it.key
                    )));
                }
            }
            ConfigType::Float => {
                let d = it
                    .default
                    .as_float()
                    .or_else(|| it.default.as_integer().map(|i| i as f64))
                    .ok_or_else(|| {
                        PluginError::Manifest(format!(
                            "config key {:?}: type=float 但 default 不是数值",
                            it.key
                        ))
                    })?;
                if let Some(min) = it.min
                    && d < min
                {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: default {d} < min {min}",
                        it.key
                    )));
                }
                if let Some(max) = it.max
                    && d > max
                {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: default {d} > max {max}",
                        it.key
                    )));
                }
            }
            ConfigType::String => {
                if it.default.as_str().is_none() {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: type=string 但 default 不是字符串",
                        it.key
                    )));
                }
            }
            ConfigType::Enum => {
                if it.options.is_empty() {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: type=enum 但 options 为空",
                        it.key
                    )));
                }
                let mut opts = std::collections::HashSet::new();
                for o in &it.options {
                    if !opts.insert(o.clone()) {
                        return Err(PluginError::Manifest(format!(
                            "config key {:?}: options 候选 {o:?} 重复",
                            it.key
                        )));
                    }
                }
                let d = it.default.as_str().ok_or_else(|| {
                    PluginError::Manifest(format!(
                        "config key {:?}: type=enum 但 default 不是字符串",
                        it.key
                    ))
                })?;
                if !it.options.iter().any(|o| o == d) {
                    return Err(PluginError::Manifest(format!(
                        "config key {:?}: default {d:?} 不在 options {:#?} 内",
                        it.key, it.options
                    )));
                }
            }
        }
    }
    Ok(())
}

/// id 合法字符：小写字母/数字/`-`/`_`。
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// 宿主自定义的清单段：`plugin.kdl` 顶层一个由宿主认领的节点
/// （名字见 [`crate::HostDescriptor::manifest_sections`]）。pluginkit 不解释
/// 内容，只原样保存节点的源码，宿主用自己的 KDL 解析器读。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestSection {
    /// 节点名，如 `site`。
    pub name: String,
    /// 节点的源码原文：从节点名到子节点块的 `}`，不含前导注释和后面的换行。
    pub source: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PluginManifest {
    /// 全局唯一 slug，如 `rom-scraper`。
    pub id: String,
    pub name: String,
    /// 插件自身版本（semver 字符串，宿主只展示不解析）。
    pub version: String,
    /// 插件目标 API 版本。须为 `1..=[PLUGIN_API_VERSION]`：
    /// 宿主加 API（向后兼容）不升版本号，老 manifest 继续可加载；
    /// 只有破坏性变更才升 [`PLUGIN_API_VERSION`]。
    pub api_version: u32,
    /// 入口脚本，相对插件目录。
    pub entry: String,
    /// 分发形态：`source`（默认，入口是 .rhai 源码）或 `grain`（入口是
    /// rhai grain 字节码 `<entry>.rgrn`，无源码交付）。grain 模式要求
    /// `<entry>.fns.json` 函数表 sidecar 同在（宿主 has_fn 数据源），
    /// 且不支持热重载；完整性由 ed25519 签名保证（见 [`crate::sign`]）。
    #[serde(default)]
    pub distribution: Distribution,
    /// 申请的权限集。宿主函数按权限**条件注册**：没权限 = 函数不存在。
    pub permissions: Vec<String>,
    /// 网络出站声明：`net` 权限申请后，这里列出插件要访问的 URL 模式
    /// （glob，形如 `https://api.github.com/repos/*`）。非空时脚本只能
    /// 发起匹配的请求，安装/启用界面应把清单展示给用户确认；空 = 不在
    /// URL 层限制（仍受宿主出站策略约束）。见 [`crate::net`]。
    #[serde(default)]
    pub net_urls: Vec<String>,
    /// 配置项声明（`[[config]]` 数组）。声明后宿主渲染设置界面，脚本经
    /// `config_*` 函数读写（需申请 `config` 权限）。值持久化在插件私有
    /// KV 存储的保留前缀下，不占 storage_* 的键名空间。
    #[serde(default)]
    pub config: Vec<ConfigItem>,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    /// 宿主认领的顶层节点（按出现顺序）。只有 KDL 写法能携带；`plugin.toml`
    /// 写了 `[[sections]]` 会被拒绝。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sections: Vec<ManifestSection>,
    /// 这个插件面向的宿主：宿主在描述文件 `pluginkit-host.toml` 顶层声明的
    /// `id`。写了的话，别的宿主装载、安装它时拒绝。缺省 = 任何宿主。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    /// 要求的最低宿主版本（`x.y.z`），要和 `host` 一起写。宿主描述文件没
    /// 声明 `version` 时无法核对，只告警。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_host_version: Option<String>,
}

impl Default for PluginManifest {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            version: "0.1.0".into(),
            api_version: PLUGIN_API_VERSION,
            entry: "main.rhai".into(),
            distribution: Distribution::Source,
            permissions: Vec::new(),
            net_urls: Vec::new(),
            config: Vec::new(),
            author: String::new(),
            description: String::new(),
            sections: Vec::new(),
            host: None,
            min_host_version: None,
        }
    }
}

impl PluginManifest {
    pub fn parse(src: &str) -> Result<Self, PluginError> {
        let m: PluginManifest =
            toml::from_str(src).map_err(|e| PluginError::Manifest(format!("plugin.toml: {e}")))?;
        if !m.sections.is_empty() {
            return Err(PluginError::Manifest(
                "plugin.toml 不支持宿主自定义段（[[sections]]），请改用 plugin.kdl".into(),
            ));
        }
        m.validate()?;
        Ok(m)
    }

    /// 解析 `plugin.kdl`。字段与 TOML 写法同名同义：`a = b` 写成 `a b`，
    /// 数组逐个写（`permissions "ui" "net"`），`[[config]]` 的每一项是一个
    /// `config { … }` 块。校验与 TOML 写法相同。顶层出现未知节点一律报错；
    /// 宿主自己的节点走 [`Self::parse_kdl_with_sections`]。
    pub fn parse_kdl(src: &str) -> Result<Self, PluginError> {
        Self::parse_kdl_with_sections(src, &[])
    }

    /// [`Self::parse_kdl`]：`sections` 是宿主认领的顶层节点名，这些节点
    /// 不解释、原文存进 [`Self::sections`]；没在 `sections` 里的仍是未知字段。
    pub fn parse_kdl_with_sections(src: &str, sections: &[String]) -> Result<Self, PluginError> {
        let m = crate::manifest_kdl::parse(src, sections)?;
        m.validate()?;
        Ok(m)
    }

    /// 按文件名选写法解析：`plugin.kdl` 按 KDL，其余按 TOML。不认领宿主
    /// 清单段。
    pub fn parse_named(file_name: &str, src: &str) -> Result<Self, PluginError> {
        Self::parse_named_with_sections(file_name, src, &[])
    }

    /// [`Self::parse_named`]：`sections` 只对 KDL 写法生效，TOML 写法不认领。
    pub fn parse_named_with_sections(
        file_name: &str,
        src: &str,
        sections: &[String],
    ) -> Result<Self, PluginError> {
        match ManifestFormat::of(file_name) {
            Some(ManifestFormat::Kdl) => Self::parse_kdl_with_sections(src, sections),
            _ => Self::parse(src),
        }
    }

    pub fn validate(&self) -> Result<(), PluginError> {
        if !valid_id(&self.id) {
            return Err(PluginError::Manifest(format!(
                "非法插件 id {:?}（需小写字母/数字/-/_，≤64 字符）",
                self.id
            )));
        }
        if self.name.trim().is_empty() {
            return Err(PluginError::Manifest("缺少插件名 name".into()));
        }
        if self.api_version == 0 || self.api_version > PLUGIN_API_VERSION {
            return Err(PluginError::ApiVersion {
                need: self.api_version,
                have: PLUGIN_API_VERSION,
            });
        }
        if self.entry.trim().is_empty() {
            return Err(PluginError::Manifest("缺少入口 entry".into()));
        }
        // 面向哪个宿主：id 同插件 id 的字符规则；版本是 x.y.z，且离不开 host
        if let Some(host) = &self.host
            && !valid_id(host)
        {
            return Err(PluginError::Manifest(format!(
                "host {host:?} 非法（需小写字母/数字/-/_，≤64 字符）"
            )));
        }
        if let Some(min) = &self.min_host_version {
            if self.host.is_none() {
                return Err(PluginError::Manifest(
                    "写了 min_host_version 但没写 host：最低宿主版本要和面向的宿主一起声明".into(),
                ));
            }
            if version_parts(min).is_none() {
                return Err(PluginError::Manifest(format!(
                    "min_host_version {min:?} 不是 x.y.z 形式的版本号"
                )));
            }
        }
        // 网络声明格式：安装前就拦下写错的模式，别等到运行期才报错。
        for pat in &self.net_urls {
            if let Err(e) = crate::net::validate_url_pattern(pat) {
                return Err(PluginError::Manifest(format!("net_urls {pat:?}: {e}")));
            }
        }
        // 配置声明自洽性：键/类型/默认值/界互相矛盾在加载期就报。
        validate_config(&self.config)?;
        // 申请了 config 权限却没声明任何配置项：多半是清单写漏 [[config]]，
        // 警告级别提示（函数存在但调用必报错）。
        if self.permissions.iter().any(|p| p == "config") && self.config.is_empty() {
            return Err(PluginError::Manifest(
                "申请了 config 权限但未声明任何 [[config]] 配置项".into(),
            ));
        }
        Ok(())
    }

    /// 已声明的配置项（宿主设置界面 / 文档展示用）。
    pub fn config_items(&self) -> &[ConfigItem] {
        &self.config
    }

    /// 配置项展示名：label 空时回退 key（声明可不填 label）。
    pub fn config_label(item: &ConfigItem) -> &str {
        if item.label.is_empty() {
            &item.key
        } else {
            &item.label
        }
    }

    /// 网络出站声明（安装/启用确认界面直接展示这份清单）。
    pub fn net_urls(&self) -> &[String] {
        &self.net_urls
    }

    /// 宿主认领的清单段（按清单里的出现顺序）。
    pub fn sections(&self) -> &[ManifestSection] {
        &self.sections
    }

    /// 名为 `name` 的清单段的源码原文；清单里没有这个段返回 `None`。
    pub fn section(&self, name: &str) -> Option<&str> {
        self.sections
            .iter()
            .find(|s| s.name == name)
            .map(|s| s.source.as_str())
    }

    pub fn permission_set(&self) -> std::collections::HashSet<String> {
        self.permissions.iter().cloned().collect()
    }
}

/// 比较两个 `x.y.z` 版本号（逐段按数值比，段数少的补 0；`1.2` < `1.10`）。
/// 预发布标签之类跟在后面的内容忽略。任一个不是这种形式返回 None。
pub fn compare_versions(a: &str, b: &str) -> Option<std::cmp::Ordering> {
    let a = version_parts(a)?;
    let b = version_parts(b)?;
    let width = a.len().max(b.len());
    Some(
        (0..width)
            .map(|i| {
                (
                    a.get(i).copied().unwrap_or(0),
                    b.get(i).copied().unwrap_or(0),
                )
            })
            .find(|(x, y)| x != y)
            .map_or(std::cmp::Ordering::Equal, |(x, y)| x.cmp(&y)),
    )
}

/// `x.y.z` 的数值段。最多四段、每段非空，后面跟 `-` 或 `+` 的部分不要。
fn version_parts(version: &str) -> Option<Vec<u64>> {
    let core = version.split(['-', '+']).next()?;
    let parts: Vec<u64> = core
        .split('.')
        .map(|part| part.parse().ok())
        .collect::<Option<_>>()?;
    (!parts.is_empty() && parts.len() <= 4).then_some(parts)
}

/// 两份清单的权限差异。插件升级时宿主据此决定要不要让用户重新确认：
/// [`crate::PluginHost::set_plugin_grants`] 存的授权集不会自动跟随新增的
/// 权限，新权限默认是没授予的。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PermissionDiff {
    /// 新版本新增申请的权限（按新清单里的顺序）。
    pub permissions_added: Vec<String>,
    /// 新版本不再申请的权限。
    pub permissions_removed: Vec<String>,
    /// 新版本新增的出站地址声明。
    pub net_urls_added: Vec<String>,
}

impl PermissionDiff {
    /// 新版本要的比旧版本多（权限或出站地址）。
    pub fn is_expansion(&self) -> bool {
        !self.permissions_added.is_empty() || !self.net_urls_added.is_empty()
    }
}

/// 比较升级前后的两份清单，见 [`PermissionDiff`]。
pub fn permission_diff(old: &PluginManifest, new: &PluginManifest) -> PermissionDiff {
    PermissionDiff {
        permissions_added: new
            .permissions
            .iter()
            .filter(|p| !old.permissions.contains(p))
            .cloned()
            .collect(),
        permissions_removed: old
            .permissions
            .iter()
            .filter(|p| !new.permissions.contains(p))
            .cloned()
            .collect(),
        net_urls_added: new
            .net_urls
            .iter()
            .filter(|u| !old.net_urls.contains(u))
            .cloned()
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ok() {
        let m = PluginManifest::parse(
            r#"
id = "rom-scraper"
name = "ROM 刮削器"
version = "0.2.0"
api_version = 1
permissions = ["ui", "net", "storage"]
"#,
        )
        .unwrap();
        assert_eq!(m.id, "rom-scraper");
        assert_eq!(m.entry, "main.rhai");
        assert_eq!(m.permissions.len(), 3);
    }

    #[test]
    fn host_and_minimum_version_are_validated_up_front() {
        let ok = PluginManifest::parse_kdl(
            "id \"a\"\nname \"x\"\nhost \"anyemu\"\nmin_host_version \"0.4.1\"\n",
        )
        .unwrap();
        assert_eq!(ok.host.as_deref(), Some("anyemu"));
        assert_eq!(ok.min_host_version.as_deref(), Some("0.4.1"));
        // 写出再读回不变；没写这两个字段的清单写出时也不会多出来
        assert_eq!(
            PluginManifest::parse_kdl(&crate::manifest_kdl::write(&ok)).unwrap(),
            ok
        );
        let plain = crate::manifest_kdl::write(&PluginManifest::parse_kdl(KDL).unwrap());
        assert!(!plain.contains("host"), "{plain}");
        // TOML 写法同名同义
        let toml = PluginManifest::parse(
            "id = \"a\"\nname = \"x\"\nhost = \"anyemu\"\nmin_host_version = \"0.4.1\"\n",
        )
        .unwrap();
        assert_eq!(toml.host, ok.host);
        assert_eq!(toml.min_host_version, ok.min_host_version);

        let err = |src: &str| PluginManifest::parse_kdl(src).unwrap_err().to_string();
        assert!(err("id \"a\"\nname \"x\"\nhost \"AnyEmu\"\n").contains("host \"AnyEmu\" 非法"));
        assert!(err("id \"a\"\nname \"x\"\nmin_host_version \"0.4\"\n").contains("没写 host"));
        assert!(
            err("id \"a\"\nname \"x\"\nhost \"h\"\nmin_host_version \"0.4.x\"\n")
                .contains("不是 x.y.z")
        );
    }

    /// 每个 `config { … }` 块是一项，同 TOML 的 `[[config]]`：可以写多个。
    #[test]
    fn kdl_accepts_several_config_blocks() {
        let src = r#"id "launcher"
name "启动器"
permissions "config"
config {
    key "columns"
    type "int"
    default 6
}
config {
    key "show_badges"
    type "bool"
    default #true
}
"#;
        let kdl = PluginManifest::parse_kdl(src).unwrap();
        let toml = PluginManifest::parse(
            "id = \"launcher\"\nname = \"启动器\"\npermissions = [\"config\"]\n\n[[config]]\nkey = \"columns\"\ntype = \"int\"\ndefault = 6\n\n[[config]]\nkey = \"show_badges\"\ntype = \"bool\"\ndefault = true\n",
        )
        .unwrap();
        assert_eq!(kdl, toml);
        assert_eq!(kdl.config.len(), 2);
        assert_eq!(
            PluginManifest::parse_kdl(&crate::manifest_kdl::write(&kdl)).unwrap(),
            kdl
        );
        // 别的字段照旧不能写两遍
        let err = PluginManifest::parse_kdl("id \"a\"\nname \"x\"\nname \"y\"\n").unwrap_err();
        assert!(err.to_string().contains("字段 name 写了两次"));
    }

    #[test]
    fn secret_config_items_round_trip_through_kdl() {
        let src = "id \"a\"\nname \"x\"\npermissions \"config\"\nconfig {
    key \"api_key\"\n    type \"secret\"\n    label \"API 密钥\"\n}\n";
        let m = PluginManifest::parse_kdl(src).unwrap();
        assert!(m.config[0].is_secret());
        assert_eq!(m.config[0].default, toml::Value::String(String::new()));
        let out = crate::manifest_kdl::write(&m);
        assert!(out.contains("type \"secret\""), "{out}");
        assert_eq!(PluginManifest::parse_kdl(&out).unwrap(), m);
    }

    #[test]
    fn versions_compare_numerically_per_segment() {
        use std::cmp::Ordering::*;
        assert_eq!(compare_versions("0.4.1", "0.4.1"), Some(Equal));
        assert_eq!(compare_versions("0.4", "0.4.0"), Some(Equal));
        assert_eq!(compare_versions("0.4.10", "0.4.9"), Some(Greater));
        assert_eq!(compare_versions("0.5.0-beta", "0.4.9"), Some(Greater));
        assert_eq!(compare_versions("1.0", "0.9.9"), Some(Greater));
        assert_eq!(compare_versions("x", "0.4"), None);
        assert_eq!(compare_versions("", "0.4"), None);
        assert_eq!(compare_versions("0..1", "0.4"), None);
    }

    #[test]
    fn parse_net_urls() {
        let m = PluginManifest::parse(
            r#"
id = "scraper"
name = "刮削器"
version = "0.1.0"
api_version = 1
permissions = ["net"]
net_urls = ["https://api.github.com/repos/*", "https://api.hasheous.org/*"]
"#,
        )
        .unwrap();
        assert_eq!(m.net_urls().len(), 2);
        // 缺省字段：老 manifest 无 net_urls 也能加载（向后兼容）
        let old = PluginManifest::parse("id = \"a\"\nname = \"x\"\napi_version = 1").unwrap();
        assert!(old.net_urls().is_empty());
        // 格式错误的声明在加载期拦截
        let err = PluginManifest::parse(
            "id = \"a\"\nname = \"x\"\napi_version = 1\nnet_urls = [\"ftp://example.com\"]",
        )
        .unwrap_err();
        assert!(err.to_string().contains("net_urls"), "{err}");
    }

    #[test]
    fn reject_bad_id() {
        let err =
            PluginManifest::parse("id = \"Bad ID\"\nname = \"x\"\napi_version = 1").unwrap_err();
        assert!(err.to_string().contains("非法插件 id"));
    }

    #[test]
    fn reject_wrong_api_version() {
        let err = PluginManifest::parse("id = \"a\"\nname = \"x\"\napi_version = 99").unwrap_err();
        assert!(matches!(err, PluginError::ApiVersion { .. }));
    }

    #[test]
    fn parse_config_schema() {
        let m = PluginManifest::parse(
            r#"
id = "launcher"
name = "启动器"
version = "0.1.0"
api_version = 1
permissions = ["config", "storage"]

[[config]]
key = "columns"
type = "int"
default = 6
min = 1
max = 12
label = "每行磁贴数"

[[config]]
key = "cover_mode"
type = "enum"
default = "fill"
options = ["fill", "fit"]

[[config]]
key = "show_badges"
type = "bool"
default = true

[[config]]
key = "title"
default = "我的游戏"
"#,
        )
        .unwrap();
        assert_eq!(m.config.len(), 4);
        // type 缺省按 string
        assert_eq!(m.config[3].kind, ConfigType::String);
        // label 空回退 key
        assert_eq!(PluginManifest::config_label(&m.config[3]), "title");
        assert_eq!(PluginManifest::config_label(&m.config[0]), "每行磁贴数");
        // 老 manifest 无 config 段照常加载
        let old = PluginManifest::parse("id = \"a\"\nname = \"x\"\napi_version = 1").unwrap();
        assert!(old.config.is_empty());
    }

    #[test]
    fn reject_bad_config_schema() {
        let head = "id = \"a\"\nname = \"x\"\napi_version = 1\npermissions = [\"config\"]\n";
        // default 超界
        let err = PluginManifest::parse(&format!(
            "{head}\n[[config]]\nkey = \"n\"\ntype = \"int\"\ndefault = 20\nmin = 1\nmax = 12"
        ))
        .unwrap_err();
        assert!(err.to_string().contains("max"), "{err}");
        // default 类型不匹配
        let err = PluginManifest::parse(&format!(
            "{head}\n[[config]]\nkey = \"n\"\ntype = \"bool\"\ndefault = 1"
        ))
        .unwrap_err();
        assert!(err.to_string().contains("bool"), "{err}");
        // 枚举 default 不在候选内
        let err = PluginManifest::parse(&format!(
            "{head}\n[[config]]\nkey = \"m\"\ntype = \"enum\"\ndefault = \"c\"\noptions = [\"a\", \"b\"]"
        ))
        .unwrap_err();
        assert!(err.to_string().contains("options"), "{err}");
        // 键重复
        let dup = format!(
            "{head}\n[[config]]\nkey = \"k\"\ndefault = \"v\"\n[[config]]\nkey = \"k\"\ndefault = \"v2\""
        );
        let err = PluginManifest::parse(&dup).unwrap_err();
        assert!(err.to_string().contains("重复"), "{err}");
        // 键非法字符
        let err = PluginManifest::parse(&format!(
            "{head}\n[[config]]\nkey = \"Bad-Key\"\ndefault = \"v\""
        ))
        .unwrap_err();
        assert!(err.to_string().contains("非法"), "{err}");
        // 申请 config 权限但没声明任何配置项
        let err = PluginManifest::parse(head).unwrap_err();
        assert!(err.to_string().contains("config 权限"), "{err}");
    }

    const KDL: &str = r#"// 中文注释
id "launcher"
name "启动器"
permissions "config"

config {
    key "columns"
    type "int"
    default 6
    min 1
    max 12
    options "a" "b"
}
"#;

    #[test]
    fn parse_kdl_reads_the_same_fields_as_toml() {
        let kdl = PluginManifest::parse_kdl(KDL).unwrap();
        let toml = PluginManifest::parse(
            r#"
id = "launcher"
name = "启动器"
permissions = ["config"]

[[config]]
key = "columns"
type = "int"
default = 6
min = 1
max = 12
options = ["a", "b"]
"#,
        )
        .unwrap();
        assert_eq!(kdl, toml);
        // 按文件名选写法
        assert_eq!(PluginManifest::parse_named("plugin.kdl", KDL).unwrap(), kdl);
        assert_eq!(
            PluginManifest::parse_named("plugin.toml", "id = \"a\"\nname = \"x\"\n")
                .unwrap()
                .id,
            "a"
        );
        // 缺省字段与 TOML 一致
        assert_eq!(kdl.version, "0.1.0");
        assert_eq!(kdl.entry, "main.rhai");
        assert_eq!(kdl.api_version, PLUGIN_API_VERSION);
        // 写出再读回，清单不变
        assert_eq!(
            PluginManifest::parse_kdl(&crate::manifest_kdl::write(&kdl)).unwrap(),
            kdl
        );
    }

    #[test]
    fn kdl_float_default_accepts_an_integer_literal() {
        let m = PluginManifest::parse_kdl(
            r#"id "a"
name "x"
distribution "grain"
permissions "ui" "net"
config {
    key "zoom"
    type "float"
    default 1
}
"#,
        )
        .unwrap();
        assert_eq!(m.permissions, ["ui", "net"]);
        assert_eq!(m.distribution, Distribution::Grain);
        assert_eq!(m.config[0].default, toml::Value::Integer(1));
    }

    #[test]
    fn reject_bad_kdl() {
        let err = |src: &str| PluginManifest::parse_kdl(src).unwrap_err().to_string();
        // 语法错误带行号
        assert!(
            err("// 中文注释\nid \"a\"\nname =\n").contains("第 3 行"),
            "{}",
            err("// 中文注释\nid \"a\"\nname =\n")
        );
        assert!(err("id \"a\"\nname \"x\"\npermissons \"ui\"\n").contains("未知字段"));
        assert!(err("id \"a\"\nid \"b\"\nname \"x\"\n").contains("写了两次"));
        assert!(err("id \"a\"\nname \"x\"\napi_version \"1\"\n").contains("需要非负整数"));
        assert!(err("id \"a\"\nname \"x\"\npermissions \"ui\" 1\n").contains("字符串"));
        assert!(err("id \"a\"\nname\n").contains("缺值"));
        assert!(err("id \"a\"\nname \"x\" \"y\"\n").contains("只能有一个值"));
        let config = |body: &str| {
            format!("id \"a\"\nname \"x\"\npermissions \"config\"\nconfig {{\n{body}\n}}\n")
        };
        assert!(
            err(&config(
                "    key \"n\"\n    type \"int\"\n    default 20\n    min 1\n    max 12"
            ))
            .contains("max")
        );
        assert!(err(&config("    key \"n\"\n    type \"text\"\n    default 1")).contains("type"));
        assert!(err(&config("    key \"n\"\n    default #null")).contains("default"));
        assert!(err(&config("    key \"n\"\n    default \"v\"\n    extra 1")).contains("未知字段"));
        // 语义校验与 TOML 写法共用
        assert!(err("id \"Bad\"\nname \"x\"\n").contains("非法插件 id"));
        assert!(err("id \"a\"\nname \"x\"\npermissions \"config\"\n").contains("config 权限"));
    }

    const SITE: &str = "// 中文注释\nid \"a\"\nname \"x\"\n\nsite \"main\" {\n    kind \"视频\"\n    fields {\n        title \"标题\"\n    }\n}\n\ndescription \"d\"\n";

    #[test]
    fn host_sections_are_captured_verbatim() {
        let names = vec!["site".to_string()];
        // 不认领的入口照旧按未知字段拒绝，行号指向宿主的节点
        let err = PluginManifest::parse_kdl(SITE).unwrap_err().to_string();
        assert!(
            err.contains("未知字段 \"site\"") && err.contains("第 5 行"),
            "{err}"
        );
        let m = PluginManifest::parse_kdl_with_sections(SITE, &names).unwrap();
        assert_eq!(
            m.section("site"),
            Some(
                "site \"main\" {\n    kind \"视频\"\n    fields {\n        title \"标题\"\n    }\n}"
            )
        );
        assert_eq!(m.section("fields"), None, "子节点不是顶层段");
        assert_eq!(m.section("id"), None, "内置字段不是段");
        assert_eq!(m.sections().len(), 1);
        // 内置字段与宿主的段互不影响
        assert_eq!(m.description, "d");
        // 写回再读：段原文一字不差，清单不变
        let out = crate::manifest_kdl::write(&m);
        assert_eq!(
            PluginManifest::parse_kdl_with_sections(&out, &names).unwrap(),
            m
        );
        assert!(
            out.ends_with(&format!("{}\n", m.section("site").unwrap())),
            "{out}"
        );
        // 没有段的清单，写出时不会多出段
        let plain = crate::manifest_kdl::write(&PluginManifest::parse_kdl(KDL).unwrap());
        assert!(PluginManifest::parse_kdl(&plain).is_ok(), "{plain}");
        // 按文件名选写法的入口同样分认领与不认领
        assert!(PluginManifest::parse_named("plugin.kdl", SITE).is_err());
        assert_eq!(
            PluginManifest::parse_named_with_sections("plugin.kdl", SITE, &names)
                .unwrap()
                .section("site"),
            m.section("site")
        );
        // serde 往返
        let json = serde_json::to_string(&m).unwrap();
        assert_eq!(serde_json::from_str::<PluginManifest>(&json).unwrap(), m);
    }

    #[test]
    fn host_sections_reject_duplicates_and_toml() {
        let names = vec!["site".to_string()];
        let err = PluginManifest::parse_kdl_with_sections(
            "id \"a\"\nname \"x\"\nsite \"1\"\nsite \"2\"\n",
            &names,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("字段 site 写了两次") && err.contains("第 4 行"),
            "{err}"
        );
        // TOML 写法带不了宿主段
        let err = PluginManifest::parse(
            "id = \"a\"\nname = \"x\"\n\n[[sections]]\nname = \"site\"\nsource = \"site {}\"\n",
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("不支持宿主自定义段"), "{err}");
        assert!(
            PluginManifest::parse_named_with_sections(
                "plugin.toml",
                "id = \"a\"\nname = \"x\"\n",
                &names
            )
            .is_ok()
        );
    }
}
