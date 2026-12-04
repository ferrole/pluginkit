//! 宿主描述文件（`pluginkit-host.toml`）：宿主的契约，运行期与静态工具
//! 读的是同一份。
//!
//! - 宿主启动时内嵌加载，[`PluginHost::install_host_descriptor`] 登记进
//!   宿主：权限、hook 事件的投递范围生效，任务类型和处理器名留给运行期
//!   报错时区分「宿主没声明」和「声明了没接」；
//! - `pluginkit-build check` / `cli_run` 从插件目录向上找到最近的描述文件
//!   （[`HostDescriptor::discover`]），据此校验插件脚本：权限拼写、
//!   `task_run` 的类型、`host_call` 的处理器名、hook 事件名、`x_*` 节点。
//!   内置插件放在宿主的插件树里，不需要任何参数；也可以 `--host <文件>` 指定。
//!
//! ```toml
//! id = "anyemu"                   # 可选：宿主 id 和版本，插件清单的 host / min_host_version 与它们核对
//! version = "0.4.0"
//!
//! [[permissions]]
//! name = "platform"
//! description = "平台/运行态只读查询（host_call 处理器按它 gating）"
//! # functions = ["host_router"]   # 可选：引擎钩子注册的原生函数
//!
//! [[tasks]]                      # 宿主注册了执行器的 task_run 类型
//! kind = "http"
//! description = "HTTP 请求"
//!
//! [[hook_events]]                # 宿主触发的 hook 事件；scope 缺省 broadcast
//! name = "ping_back"
//! scope = "addressed"           # 可选：permission 声明了的话，订阅它需要该权限
//!
//! [[handlers]]                   # host_call 处理器
//! name = "library_selected"
//! permission = "library"
//!
//! [[ui_nodes]]                   # 宿主渲染的私有控件；permission 可选
//! type = "x_game_canvas"
//! permission = "chrome"
//!
//! [[extension_kinds]]            # 宿主自定义扩展点：脚本 register_extension(kind, …)
//! name = "route"
//! permissions = ["library", "ui"]   # 只有一个时可写 permission = "…"
//! description = "库页的路由入口"
//! [extension_kinds.opts_schema]  # 可选：opts 的 schema，JSON Schema 的子集
//! type = "object"
//! required = ["pattern"]
//! [extension_kinds.opts_schema.properties]
//! pattern = { type = "string" }
//! priority = { type = "integer", enum = [0, 1, 2] }
//!
//! [[manifest_sections]]         # 宿主认领的 plugin.kdl 顶层节点，内容由宿主自己解释
//! name = "site"
//! ```

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::PluginHost;
use crate::capabilities::HostPermission;
use crate::plugin::HookScope;

/// 宿主描述文件的固定文件名（工具向上查找用）。
pub const HOST_DESCRIPTOR_FILE: &str = "pluginkit-host.toml";

/// 宿主注册了执行器的后台任务类型（脚本 `task_run(kind, …)`）。声明了
/// `permission` 的类型，插件持有该权限才能提交。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskKind {
    pub kind: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub permission: Option<String>,
    /// 这类任务的超时（毫秒）；缺省或 0 表示不限。运行期效果同
    /// `PluginHost::set_task_timeout`。
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// `payload` 的 schema：JSON Schema 的一个子集（见 [`crate::schema`]），
    /// 写成 TOML 表。不合规的提交在 `task_run` 同步报错，runner 收不到。
    #[serde(default)]
    pub payload_schema: Option<toml::Value>,
}

/// 宿主渲染的私有控件（描述树里 `x_` 前缀的节点类型）。声明了
/// `permission` 的控件，插件持有该权限才能用，否则画占位。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UiNodeDecl {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default)]
    pub permission: String,
    #[serde(default)]
    pub description: String,
}

/// 宿主触发的 hook 事件；`scope` 缺省是广播。声明了 `permission` 的事件，
/// 插件持有该权限才能订阅。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookEvent {
    pub name: String,
    #[serde(default)]
    pub scope: HookScope,
    #[serde(default)]
    pub permission: Option<String>,
}

/// `host_call` 处理器：脚本调它要有 `permission`。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostHandler {
    pub name: String,
    pub permission: String,
    #[serde(default)]
    pub description: String,
}

/// 宿主描述文件里的一个扩展点种类（运行期登记用
/// [`crate::ExtensionKind`]）。
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionKindDecl {
    pub name: String,
    /// 登记它所需的权限，全部要有。
    #[serde(default)]
    pub permissions: Vec<String>,
    /// 只有一个权限时的简写，和 `permissions` 合并。
    #[serde(default)]
    pub permission: Option<String>,
    #[serde(default)]
    pub description: String,
    /// `opts` 的 schema：JSON Schema 的子集（见 [`crate::schema`]），写成
    /// TOML 表。
    #[serde(default)]
    pub opts_schema: Option<toml::Value>,
}

impl ExtensionKindDecl {
    /// 这个种类所需的全部权限（`permissions` 加上 `permission`）。
    pub fn permissions(&self) -> Vec<String> {
        let mut all = self.permissions.clone();
        all.extend(self.permission.iter().cloned());
        all
    }

    /// 转成运行期的登记。schema 已在 [`HostDescriptor::parse`] 校验过，
    /// 这里的转换不会失败。
    pub(crate) fn kind(&self) -> crate::ExtensionKind {
        crate::ExtensionKind {
            name: self.name.clone(),
            permissions: self.permissions(),
            opts_schema: self
                .opts_schema
                .as_ref()
                .and_then(|v| serde_json::to_value(v).ok()),
            description: self.description.clone(),
        }
    }
}

/// 宿主描述文件里认领的一个清单段：`plugin.kdl` 顶层的 `name` 节点由宿主
/// 自己解释，pluginkit 只原样保存它的源码（[`crate::ManifestSection`]）。
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ManifestSectionDecl {
    pub name: String,
}

/// 宿主描述文件的内容。未知字段报错：`[[permission]]` 这类拼错的节名不会
/// 悄悄变成「零条权限」。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostDescriptor {
    /// 宿主的 id。插件清单的 `host` 写了的话必须与它相同。
    #[serde(default)]
    pub id: Option<String>,
    /// 宿主的版本（`x.y.z`）。插件清单的 `min_host_version` 与它比。写了它
    /// 就要写 `id`。
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub permissions: Vec<HostPermission>,
    #[serde(default)]
    pub tasks: Vec<TaskKind>,
    #[serde(default)]
    pub hook_events: Vec<HookEvent>,
    #[serde(default)]
    pub handlers: Vec<HostHandler>,
    /// 宿主渲染的私有控件：描述树里 `x_` 前缀的节点类型。
    #[serde(default)]
    pub ui_nodes: Vec<UiNodeDecl>,
    /// 宿主自定义扩展点种类。
    #[serde(default)]
    pub extension_kinds: Vec<ExtensionKindDecl>,
    /// 宿主认领的清单段（`plugin.kdl` 顶层节点名）。
    #[serde(default)]
    pub manifest_sections: Vec<ManifestSectionDecl>,
}

impl HostDescriptor {
    pub fn parse(src: &str) -> Result<Self, String> {
        let descriptor: HostDescriptor =
            toml::from_str(src).map_err(|e| format!("不是合法的宿主描述文件: {e}"))?;
        if let Some(id) = &descriptor.id
            && (id.trim().is_empty() || id.len() > 64)
        {
            return Err("宿主 id 不能为空，且不超过 64 个字符".into());
        }
        if let Some(version) = &descriptor.version {
            if descriptor.id.is_none() {
                return Err("写了 version 但没写 id：宿主版本要和宿主 id 一起声明".into());
            }
            if crate::manifest::compare_versions(version, version).is_none() {
                return Err(format!("宿主版本 {version:?} 不是 x.y.z 形式的版本号"));
            }
        }
        let mut seen = HashSet::new();
        for permission in &descriptor.permissions {
            if permission.name.trim().is_empty() {
                return Err("[[permissions]] 里的 name 不能为空".into());
            }
            if !seen.insert(permission.name.as_str()) {
                return Err(format!("权限 {:?} 声明了两次", permission.name));
            }
        }
        let mut task_seen = HashSet::new();
        for task in &descriptor.tasks {
            if task.kind.trim().is_empty() {
                return Err("[[tasks]] 里的 kind 不能为空".into());
            }
            if !task_seen.insert(task.kind.as_str()) {
                return Err(format!("任务类型 {:?} 声明了两次", task.kind));
            }
        }
        let mut event_seen = HashSet::new();
        for event in &descriptor.hook_events {
            if event.name.trim().is_empty() {
                return Err("[[hook_events]] 里的 name 不能为空".into());
            }
            if !event_seen.insert(event.name.as_str()) {
                return Err(format!("hook 事件 {:?} 声明了两次", event.name));
            }
            if event
                .permission
                .as_ref()
                .is_some_and(|p| p.trim().is_empty())
            {
                return Err(format!(
                    "hook 事件 {:?} 的 permission 不能是空串",
                    event.name
                ));
            }
        }
        let mut handler_seen = HashSet::new();
        for handler in &descriptor.handlers {
            if handler.name.trim().is_empty() {
                return Err("[[handlers]] 里的 name 不能为空".into());
            }
            if handler.permission.trim().is_empty() {
                return Err(format!("处理器 {:?} 没写 permission", handler.name));
            }
            if !handler_seen.insert(handler.name.as_str()) {
                return Err(format!("处理器 {:?} 声明了两次", handler.name));
            }
        }
        let mut node_seen = HashSet::new();
        for node in &descriptor.ui_nodes {
            if node.ty.trim().is_empty() {
                return Err("[[ui_nodes]] 里的 type 不能为空".into());
            }
            if !node.ty.starts_with("x_") {
                return Err(format!(
                    "[[ui_nodes]] 里的 {:?} 不是 x_ 前缀的私有控件",
                    node.ty
                ));
            }
            if !node_seen.insert(node.ty.as_str()) {
                return Err(format!("私有控件 {:?} 声明了两次", node.ty));
            }
        }
        let mut kind_seen = HashSet::new();
        for kind in &descriptor.extension_kinds {
            if kind.name.trim().is_empty() {
                return Err("[[extension_kinds]] 里的 name 不能为空".into());
            }
            if !kind_seen.insert(kind.name.as_str()) {
                return Err(format!("扩展点种类 {:?} 声明了两次", kind.name));
            }
            if kind.permissions().is_empty() {
                return Err(format!(
                    "扩展点种类 {:?} 没写权限（permission 或 permissions）",
                    kind.name
                ));
            }
            if kind.opts_schema.is_some()
                && let Err(e) = crate::schema::check_supported(&kind.kind().opts_schema.unwrap())
            {
                return Err(format!("扩展点种类 {:?} 的 {e}", kind.name));
            }
        }
        for task in &descriptor.tasks {
            if let Some(schema) = &task.payload_schema {
                let schema = serde_json::to_value(schema)
                    .map_err(|e| format!("任务类型 {:?} 的 payload_schema: {e}", task.kind))?;
                crate::schema::check_supported(&schema)
                    .map_err(|e| format!("任务类型 {:?} 的 payload_schema: {e}", task.kind))?;
            }
        }
        let mut section_seen = HashSet::new();
        for section in &descriptor.manifest_sections {
            if section.name.trim().is_empty() {
                return Err("[[manifest_sections]] 里的 name 不能为空".into());
            }
            if crate::manifest_kdl::BUILTIN_FIELDS.contains(&section.name.as_str()) {
                return Err(format!(
                    "清单段 {:?} 与 plugin.kdl 的内置字段重名",
                    section.name
                ));
            }
            if !section_seen.insert(section.name.as_str()) {
                return Err(format!("清单段 {:?} 声明了两次", section.name));
            }
        }
        Ok(descriptor)
    }

    /// 认领的清单段名（传给 [`crate::PluginManifest::parse_kdl_with_sections`]）。
    pub fn manifest_section_names(&self) -> Vec<String> {
        self.manifest_sections
            .iter()
            .map(|s| s.name.clone())
            .collect()
    }

    /// 把描述文件登记进宿主（装载插件之前调用）：
    /// - 权限：登记为已知，缺权限的报错指向它；
    /// - hook 事件：登记投递范围和订阅权限；
    /// - 任务类型：声明了权限的提交点校验，声明了 payload schema 的提交点
    ///   按 schema 校验；
    /// - 任务类型、处理器名：只记名字，脚本用到而宿主没接时报错能说清
    ///   是「没声明」还是「声明了没接」；声明了权限的任务类型，提交点校验；
    /// - `x_*` 节点的权限：留给渲染方校验（pluginkit-gpui 在渲染时查）；
    /// - 清单段名：装载、安装、验签解析 `plugin.kdl` 时认领这些顶层节点。
    pub fn install(&self, host: &PluginHost) {
        for permission in &self.permissions {
            let functions: Vec<&str> = permission.functions.iter().map(String::as_str).collect();
            host.register_permission(&permission.name, &functions, &permission.description);
        }
        for event in &self.hook_events {
            host.declare_hook_event(&event.name, event.scope);
            if let Some(permission) = &event.permission {
                host.set_hook_permission(&event.name, Some(permission));
            }
        }
        host.handles.tasks.declare_kinds(
            self.tasks.iter().map(|t| t.kind.clone()).collect(),
            self.tasks
                .iter()
                .filter_map(|t| t.permission.clone().map(|p| (t.kind.clone(), p)))
                .collect(),
            self.tasks
                .iter()
                .filter_map(|t| {
                    let ms = t.timeout_ms?;
                    (ms > 0).then(|| (t.kind.clone(), std::time::Duration::from_millis(ms)))
                })
                .collect(),
            self.tasks
                .iter()
                .filter_map(|t| {
                    t.payload_schema
                        .as_ref()
                        .and_then(|schema| serde_json::to_value(schema).ok())
                        .map(|schema| (t.kind.clone(), schema))
                })
                .collect(),
        );
        crate::plugin::lock_write(&host.handles.handlers)
            .declare(self.handlers.iter().map(|h| h.name.clone()));
        for kind in &self.extension_kinds {
            host.install_extension_kind(kind.kind());
        }
        // 清单段名：宿主装载/安装时据此认领 plugin.kdl 的顶层节点
        *crate::plugin::lock_write(&host.handles.manifest_sections) = self.manifest_section_names();
    }

    /// 从插件目录向上找最近的宿主描述文件（插件目录自身不算）。这只是
    /// 静态工具的便利：向上找到的那份未必是真宿主的，所以调用方要把用到的
    /// 路径报给用户；运行期认的永远是宿主自己登记的权限。
    pub fn discover(plugin_dir: &Path) -> Result<Option<(PathBuf, HostDescriptor)>, String> {
        let mut dir = plugin_dir.parent();
        while let Some(current) = dir {
            let candidate = current.join(HOST_DESCRIPTOR_FILE);
            if candidate.is_file() {
                let src = std::fs::read_to_string(&candidate)
                    .map_err(|e| format!("{} 读取失败: {e}", candidate.display()))?;
                let descriptor =
                    Self::parse(&src).map_err(|e| format!("{} {e}", candidate.display()))?;
                return Ok(Some((candidate, descriptor)));
            }
            dir = current.parent();
        }
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
[[permissions]]
name = "platform"
description = "平台/运行态只读查询"

[[permissions]]
name = "math"
functions = ["host_add"]
"#;

    fn temp_dir() -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pluginkit-host-descriptor-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    const FULL: &str = r#"
[[permissions]]
name = "platform"

[[tasks]]
kind = "http"
description = "HTTP 请求"

[[tasks]]
kind = "launch"
description = "启动游戏"
permission = "library"
timeout_ms = 1500

[[hook_events]]
name = "game_started"

[[hook_events]]
name = "ping_back"
scope = "addressed"

[[handlers]]
name = "library_selected"
permission = "library"

[[ui_nodes]]
type = "x_game_canvas"
permission = "chrome"

[[manifest_sections]]            # 宿主认领的 plugin.kdl 顶层节点
name = "site"
"#;

    #[test]
    fn parse_reads_the_full_contract() {
        let d = HostDescriptor::parse(FULL).unwrap();
        assert_eq!(
            d.manifest_sections,
            [ManifestSectionDecl {
                name: "site".into()
            }]
        );
        assert_eq!(d.manifest_section_names(), ["site"]);
        assert_eq!(
            d.tasks,
            [
                TaskKind {
                    kind: "http".into(),
                    description: "HTTP 请求".into(),
                    permission: None,
                    timeout_ms: None,
                    payload_schema: None,
                },
                TaskKind {
                    kind: "launch".into(),
                    description: "启动游戏".into(),
                    permission: Some("library".into()),
                    timeout_ms: Some(1500),
                    payload_schema: None,
                },
            ]
        );
        assert_eq!(
            d.hook_events,
            [
                HookEvent {
                    name: "game_started".into(),
                    scope: HookScope::Broadcast,
                    permission: None,
                },
                HookEvent {
                    name: "ping_back".into(),
                    scope: HookScope::Addressed,
                    permission: None,
                },
            ],
            "scope 缺省是广播"
        );
        assert_eq!(
            d.handlers,
            [HostHandler {
                name: "library_selected".into(),
                permission: "library".into(),
                description: String::new(),
            }]
        );
        assert_eq!(
            d.ui_nodes,
            [UiNodeDecl {
                ty: "x_game_canvas".into(),
                permission: "chrome".into(),
                description: String::new(),
            }]
        );
    }

    #[test]
    fn parse_rejects_contract_mistakes() {
        let err = |src: &str| HostDescriptor::parse(src).unwrap_err();
        assert!(err("[[task]]\nkind = \"http\"\n").contains("不是合法的宿主描述文件"));
        assert!(err("[[tasks]]\nkind = \"a\"\n[[tasks]]\nkind = \"a\"\n").contains("声明了两次"));
        assert!(err("[[tasks]]\nkinds = \"a\"\n").contains("不是合法的宿主描述文件"));
        assert!(
            err("[[tasks]]\nkind = \"a\"\ntimeout = \"1s\"\n").contains("不是合法的宿主描述文件")
        );
        assert!(
            err("[[hook_events]]\nname = \"x\"\nscope = \"any\"\n")
                .contains("不是合法的宿主描述文件")
        );
        assert!(
            err("[[hook_events]]\nname = \"x\"\npermission = \" \"\n")
                .contains("permission 不能是空串")
        );
        assert!(
            err("[[tasks]]\nkind = \"a\"\n[tasks.payload_schema]\ntype = \"object\"\nminLength = 3\n")
                .contains("payload_schema")
        );
        assert!(err("[[handlers]]\nname = \"x\"\npermission = \"\"\n").contains("没写 permission"));
        assert!(err("[[ui_nodes]]\ntype = \"button\"\n").contains("不是 x_ 前缀"));
        assert!(err("[[ui_nodes]]\ntype = \"\"\n").contains("不能为空"));
        assert!(
            err("[[ui_nodes]]\ntype = \"x_a\"\n[[ui_nodes]]\ntype = \"x_a\"\n")
                .contains("声明了两次")
        );
        assert!(err("[[manifest_sections]]\nname = \"\"\n").contains("name 不能为空"));
        assert!(err("[[manifest_sections]]\nname = \"config\"\n").contains("内置字段重名"));
        assert!(
            err("[[manifest_sections]]\nname = \"site\"\n[[manifest_sections]]\nname = \"site\"\n")
                .contains("\"site\" 声明了两次")
        );
        assert!(err("[[manifest_section]]\nname = \"site\"\n").contains("不是合法的宿主描述文件"));
        assert!(
            err("[[manifest_sections]]\nname = \"site\"\nnames = \"x\"\n")
                .contains("不是合法的宿主描述文件")
        );
        assert!(HostDescriptor::parse(FULL).is_ok(), "示例布局本身要合法");
        assert_eq!(
            HostDescriptor::parse("").unwrap(),
            HostDescriptor::default()
        );
        // 宿主 id 与版本：写在最上面；版本离不开 id
        let d = HostDescriptor::parse("id = \"anyemu\"\nversion = \"0.4.0\"\n").unwrap();
        assert_eq!(d.id.as_deref(), Some("anyemu"));
        assert_eq!(d.version.as_deref(), Some("0.4.0"));
        assert!(err("id = \"\"\n").contains("宿主 id 不能为空"));
        assert!(err("version = \"0.4.0\"\n").contains("没写 id"));
        assert!(err("id = \"h\"\nversion = \"0.4.x\"\n").contains("不是 x.y.z"));
    }

    /// 安装后：hook 事件的投递范围生效；任务类型和处理器名进运行期报错。
    #[test]
    fn install_registers_scopes_and_names_for_diagnostics() {
        let host = PluginHost::new(
            crate::SandboxPolicy::default(),
            crate::BreakerConfig::default(),
        );
        host.install_host_descriptor(&HostDescriptor::parse(FULL).unwrap());
        assert_eq!(host.hook_scope("ping_back"), Some(HookScope::Addressed));
        assert_eq!(host.hook_scope("game_started"), Some(HookScope::Broadcast));
        assert!(host.permission_known("platform"));
        assert_eq!(
            host.host_descriptor().as_deref(),
            Some(&HostDescriptor::parse(FULL).unwrap())
        );

        struct Noop;
        impl crate::TaskRunner for Noop {
            fn run(
                &self,
                _: &str,
                _: &serde_json::Value,
            ) -> Result<serde_json::Value, serde_json::Value> {
                Ok(serde_json::Value::Null)
            }
        }
        host.add_task_runner("other", std::sync::Arc::new(Noop));
        host.set_host_handler(
            "other_handler",
            "library",
            std::sync::Arc::new(|_: &str, _: &serde_json::Value| Ok(serde_json::Value::Null)),
        );
        host.load_source(
            "id = \"p\"\nname = \"p\"\npermissions = [\"tasks\", \"library\"]\n",
            r#"
fn declared_task() { task_run("http", #{}); }
fn launch() { task_run("launch", #{}); }
fn unknown_task() { task_run("zzz", #{}); }
fn declared_handler() { host_call("library_selected", #{}); }
"#,
        )
        .unwrap();
        let err = |f: &str| host.call_plugin_fn("p", f, &[]).unwrap_err().to_string();
        assert!(err("declared_task").contains("在宿主描述里声明了，但宿主没有注册执行器"));
        // 声明了权限的任务类型：有权限才过提交点，报的是后面的「没接执行器」
        assert!(err("launch").contains("没有注册执行器"));
        host.set_plugin_grants("p", Some(["tasks".to_string()].into()))
            .unwrap();
        let denied = host
            .call_plugin_fn("p", "launch", &[])
            .unwrap_err()
            .to_string();
        assert!(
            denied.contains(r#"需要 manifest permissions 申请 "library" 权限"#),
            "{denied}"
        );
        assert!(err("unknown_task").contains("宿主声明的类型: http"));
        assert!(err("declared_handler").contains("宿主声明的处理器: library_selected"));
    }

    #[test]
    fn parse_reads_permissions_and_rejects_mistakes() {
        let descriptor = HostDescriptor::parse(SAMPLE).unwrap();
        assert_eq!(descriptor.permissions.len(), 2);
        assert_eq!(descriptor.permissions[0].name, "platform");
        assert!(descriptor.permissions[0].functions.is_empty());
        assert_eq!(descriptor.permissions[1].functions, ["host_add"]);

        assert!(HostDescriptor::parse("").unwrap().permissions.is_empty());
        let err = HostDescriptor::parse("[[permission]]\nname = \"x\"\n").unwrap_err();
        assert!(err.contains("不是合法的宿主描述文件"), "{err}");
        let err = HostDescriptor::parse("[[permissions]]\nname = \"\"\n").unwrap_err();
        assert!(err.contains("name 不能为空"), "{err}");
        let duplicate = format!("{SAMPLE}\n[[permissions]]\nname = \"platform\"\n");
        let err = HostDescriptor::parse(&duplicate).unwrap_err();
        assert!(err.contains("\"platform\" 声明了两次"), "{err}");
    }

    #[test]
    fn install_makes_permissions_known_to_the_host() {
        let host = PluginHost::new(
            crate::SandboxPolicy::default(),
            crate::BreakerConfig::default(),
        );
        assert!(!host.permission_known("math"));
        assert!(host.manifest_sections().is_empty());
        HostDescriptor::parse(SAMPLE).unwrap().install(&host);
        assert!(host.manifest_sections().is_empty());
        HostDescriptor::parse(FULL).unwrap().install(&host);
        assert_eq!(host.manifest_sections(), ["site"]);
        assert!(host.permission_known("platform"));
        // 已登记的条目原样可读（名字随条目返回）
        let registered = host.host_permissions();
        assert_eq!(registered.len(), 2);
        assert_eq!(registered[0].name, "math");
    }

    #[test]
    fn discover_finds_the_nearest_ancestor_and_skips_the_plugin_dir() {
        let host_root = temp_dir();
        let plugins = host_root.join("plugins");
        let plugin = plugins.join("demo");
        std::fs::create_dir_all(&plugin).unwrap();
        std::fs::write(host_root.join(HOST_DESCRIPTOR_FILE), SAMPLE).unwrap();
        // 插件目录里夹带的一份不算数：找到的是宿主根目录那份
        std::fs::write(
            plugin.join(HOST_DESCRIPTOR_FILE),
            "[[permissions]]\nname = \"smuggled\"\n",
        )
        .unwrap();

        let (path, descriptor) = HostDescriptor::discover(&plugin).unwrap().unwrap();
        assert_eq!(path, host_root.join(HOST_DESCRIPTOR_FILE));
        assert_eq!(descriptor.permissions[0].name, "platform");

        // 更近的那份优先
        std::fs::write(
            plugins.join(HOST_DESCRIPTOR_FILE),
            "[[permissions]]\nname = \"nearer\"\n",
        )
        .unwrap();
        let (path, descriptor) = HostDescriptor::discover(&plugin).unwrap().unwrap();
        assert_eq!(path, plugins.join(HOST_DESCRIPTOR_FILE));
        assert_eq!(descriptor.permissions[0].name, "nearer");

        // 坏文件带着路径报错（不悄悄退回「没找到」）
        std::fs::write(
            plugins.join(HOST_DESCRIPTOR_FILE),
            "[[permissions]]\nname = \"\"\n",
        )
        .unwrap();
        let err = HostDescriptor::discover(&plugin).unwrap_err();
        let expected = plugins.join(HOST_DESCRIPTOR_FILE).display().to_string();
        assert!(err.contains(&expected), "{err}");

        // 向上都没有 = 没有宿主描述
        std::fs::remove_file(plugins.join(HOST_DESCRIPTOR_FILE)).unwrap();
        std::fs::remove_file(host_root.join(HOST_DESCRIPTOR_FILE)).unwrap();
        assert!(HostDescriptor::discover(&plugin).unwrap().is_none());
        std::fs::remove_dir_all(&host_root).unwrap();
    }
}
