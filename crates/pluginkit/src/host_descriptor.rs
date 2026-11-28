//! 宿主描述文件（`pluginkit-host.toml`）：宿主把自己登记的权限写在这里，
//! 运行期与静态工具读的是同一份。
//!
//! - 宿主启动时内嵌加载，[`HostDescriptor::install`] 登记进 [`PluginHost`]；
//! - `pluginkit-build check` / `cli_run` 从插件目录向上找到最近的描述文件
//!   （[`HostDescriptor::discover`]），据此校验 manifest 的权限拼写——内置
//!   插件放在宿主的插件树里，不需要任何参数；也可以 `--host <文件>` 指定。
//!
//! ```toml
//! [[permissions]]
//! name = "platform"
//! description = "平台/运行态只读查询（host_call 处理器按它 gating）"
//! # functions = ["host_router"]   # 可选：引擎钩子注册的原生函数
//! ```

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::PluginHost;
use crate::capabilities::HostPermission;

/// 宿主描述文件的固定文件名（工具向上查找用）。
pub const HOST_DESCRIPTOR_FILE: &str = "pluginkit-host.toml";

/// 宿主描述文件的内容。未知字段报错：`[[permission]]` 这类拼错的节名不会
/// 悄悄变成「零条权限」。
#[derive(Debug, Clone, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostDescriptor {
    #[serde(default)]
    pub permissions: Vec<HostPermission>,
}

impl HostDescriptor {
    pub fn parse(src: &str) -> Result<Self, String> {
        let descriptor: HostDescriptor =
            toml::from_str(src).map_err(|e| format!("不是合法的宿主描述文件: {e}"))?;
        let mut seen = HashSet::new();
        for permission in &descriptor.permissions {
            if permission.name.trim().is_empty() {
                return Err("[[permissions]] 里的 name 不能为空".into());
            }
            if !seen.insert(permission.name.as_str()) {
                return Err(format!("权限 {:?} 声明了两次", permission.name));
            }
        }
        Ok(descriptor)
    }

    /// 把权限登记进宿主（装载插件之前调用）。
    pub fn install(&self, host: &PluginHost) {
        for permission in &self.permissions {
            let functions: Vec<&str> = permission.functions.iter().map(String::as_str).collect();
            host.register_permission(&permission.name, &functions, &permission.description);
        }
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
        HostDescriptor::parse(SAMPLE).unwrap().install(&host);
        assert!(host.permission_known("math"));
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
