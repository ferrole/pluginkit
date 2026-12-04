//! new：脚手架。

use std::path::Path;

/// plugin.kdl 模板（脚手架的缺省写法）。`@ID@` / `@NAME@` 由生成时替换
/// （理由同下面的 TOML 模板）。
const TEMPLATE_KDL: &str = r#"// 插件清单（pluginkit-build new 生成）。
// 字段说明见 pluginkit 的 README；写成 plugin.toml 也行，两个文件只能有其中一个。
id "@ID@"
name "@NAME@"
version "0.1.0"
api_version 1
// 入口脚本（相对本目录）。distribution 缺省 source（.rhai 源码交付）；
// 源码不出作者机器的 grain 字节码分发见 `pluginkit-build grain` / `pack`。
entry "main.rhai"
// 面向某个宿主的插件再写宿主在 pluginkit-host.toml 里声明的 id，别的宿主会拒绝装载：
// host "some-host"
// min_host_version "1.2.0"

// 申请的权限集。宿主函数按权限「条件注册」：没申请 = 函数不存在，
// 脚本调用会得到 Function not found——按需申请，最小权限原则。
// 本模板给的是最小可用集，其余内置可选：menu/tray/panel/modal/page/hooks/storage/
// config/tasks/net/files；宿主自己的权限见它的 pluginkit-host.toml：
// - "commands"：注册全局命令（register_command），宿主经 call_command 路由；
// - "ui"：主动弹 toast / 请求重渲染（ui_toast / ui_refresh）。
permissions "commands" "ui"

// 申请了 "net" 才需要：出站 URL 白名单（glob），安装/启用界面展示给用户确认。
// net_urls "https://api.example.com/*"

author ""
description "@ID@（pluginkit-build new 脚手架）"
"#;

/// plugin.toml 模板（`pluginkit-build new --toml`）。`@ID@` / `@NAME@` 由
/// 生成时替换（rhai/toml 里含花括号，不用 format! 免转义）。
const TEMPLATE_TOML: &str = r#"# 插件清单（pluginkit-build new 生成）。字段与加载语义见 pluginkit 的 README。
id = "@ID@"
name = "@NAME@"
version = "0.1.0"
api_version = 1
# 入口脚本（相对本目录）。distribution 默认 source（.rhai 源码交付）；
# 源码不出作者机器的 grain 字节码分发见 `pluginkit-build grain` / `pack`。
entry = "main.rhai"
# 面向某个宿主的插件再写宿主在 pluginkit-host.toml 里声明的 id，别的宿主会拒绝装载：
# host = "some-host"
# min_host_version = "1.2.0"

# 申请的权限集。宿主函数按权限「条件注册」：没申请 = 函数不存在，
# 脚本调用会得到 Function not found——按需申请，最小权限原则。
# 本模板给的是最小可用集，其余内置可选：menu/tray/panel/modal/page/hooks/storage/
# config/tasks/net/files；宿主自己的权限见它的 pluginkit-host.toml：
# - "commands"：注册全局命令（register_command），宿主经 call_command 路由；
# - "ui"：主动弹 toast / 请求重渲染（ui_toast / ui_refresh）。
permissions = ["commands", "ui"]

# 申请了 "net" 才需要：出站 URL 白名单（glob），安装/启用界面展示给用户确认。
# net_urls = ["https://api.example.com/*"]

author = ""
description = "@ID@（pluginkit-build new 脚手架）"
"#;

/// 最小 main.rhai 模板。
const TEMPLATE_RHAI: &str = r#"// 最小插件示例（pluginkit-build new 生成）：注册一个命令 + 弹一条 toast。
// 宿主 API 按权限分组，见 pluginkit 的 README「脚本能用什么」。
// 要弹 toast，宿主得先注册界面回调（UiDelegate）；命令不依赖它。

// 每次激活时调用（加载、重新启用、热重载）：注册/订阅都写在这里。
fn plugin_init() {
    // 注册全局命令 "hello"，宿主把它路由到下面的 cmd_hello（权限: commands）。
    register_command("hello", "cmd_hello");
    // log_* 是常驻函数，无需任何权限。
    log_info("插件已就绪");
}

// 命令处理器：宿主触发命令 "hello" 时调用。
fn cmd_hello() {
    // ui_toast 需要 "ui" 权限（level: "ok" | "warn" | "error" | "info"）。
    ui_toast("ok", "hello from plugin");
}
"#;

/// `new_plugin` 的参数。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScaffoldOptions<'a> {
    /// 插件 id；None 时由目录名合法化得到。
    pub id: Option<&'a str>,
    /// 显示名；None 时用目录名。
    pub name: Option<&'a str>,
    /// 目录已存在、或 id 被同级插件占用时照样生成。
    pub force: bool,
    /// 生成兼容写法的 `plugin.toml`，而不是 `plugin.kdl`。
    pub toml: bool,
}

/// `new_plugin` 生成的脚手架。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scaffold {
    /// 清单里的插件 id。
    pub id: String,
    /// 生成的清单文件名（`plugin.kdl` 或 `plugin.toml`）。
    pub manifest_file: &'static str,
}

/// 目录名 → 合法插件 id：大写转小写，其余非法字符压成 '-'，连续 '-' 合并、
/// 首尾 '-' 去除，超 64 字符截断（截断后残留的尾部 '-' 一并去掉）。
fn legalize_id(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let mut collapsed = String::new();
    for c in mapped.chars() {
        if c == '-' && collapsed.ends_with('-') {
            continue;
        }
        collapsed.push(c);
    }
    let mut id: String = collapsed.trim_matches('-').chars().take(64).collect();
    while id.ends_with('-') {
        id.pop();
    }
    id
}

/// id 合法性（与 manifest::valid_id 同规则；那边是私有，这里复制一份）。
fn is_legal_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// 同级目录 id 冲突检查：脚手架常落在插件根目录（如 plugins/），与已有
/// 插件撞 id 会导致宿主按 id 卸载互相覆盖。宽松提取各
/// 清单的 id 行（解析失败不视为冲突）。
fn sibling_id_conflict(target: &Path, id: &str) -> Option<String> {
    let parent = target.parent()?;
    for entry in (std::fs::read_dir(parent).ok()?).flatten() {
        let path = entry.path();
        if path == target || !path.is_dir() {
            continue;
        }
        for file in pluginkit::MANIFEST_FILES {
            let Ok(src) = std::fs::read_to_string(path.join(file)) else {
                continue;
            };
            if src.lines().any(|line| manifest_line_id(line) == Some(id)) {
                return Some(path.display().to_string());
            }
        }
    }
    None
}

/// 清单文本里 `id` 行的值：`id = "x"`、`id "x"`、`id="x"` 都认。
fn manifest_line_id(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("id")?.trim_start();
    let rest = rest.strip_prefix('=').map_or(rest, str::trim_start);
    rest.strip_prefix('"')?.split('"').next()
}

/// 生成插件脚手架：最小清单 + `main.rhai`。目录已存在、或 id 被同级插件
/// 占用时不覆盖，除非 `force`。
pub fn new_plugin(dir: &Path, opts: ScaffoldOptions) -> Result<Scaffold, String> {
    let ScaffoldOptions {
        id: given,
        name: given_name,
        force,
        toml,
    } = opts;
    if dir.exists() && !force {
        return Err(format!(
            "目录已存在（不覆盖，--force 强制）: {}",
            dir.display()
        ));
    }
    let dir_name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("目录名不是合法 UTF-8")?;

    // id 缺省取目录名做合法化；显式给的 id 只校验不转写（合法化是给缺省用的，
    // 用户指定非法 id 直接报错更诚实）。
    let id = match given {
        Some(given) => {
            if !is_legal_id(given) {
                return Err(format!(
                    "非法插件 id {given:?}（需小写字母/数字/-/_，≤64 字符）"
                ));
            }
            given.to_string()
        }
        None => {
            let legalized = legalize_id(dir_name);
            if legalized.is_empty() {
                return Err(format!(
                    "无法从目录名 {dir_name:?} 合法化出插件 id，请用 --id 指定"
                ));
            }
            legalized
        }
    };
    let name = given_name.unwrap_or(dir_name);

    if !force && let Some(path) = sibling_id_conflict(dir, &id) {
        return Err(format!(
            "插件 id {id:?} 已被同级插件占用: {path}（--force 强制）"
        ));
    }

    std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败: {e}"))?;
    // 缺省生成 KDL 清单；--toml 用兼容写法
    let (manifest_file, template) = if toml {
        (pluginkit::MANIFEST_FILE, TEMPLATE_TOML)
    } else {
        (pluginkit::MANIFEST_KDL_FILE, TEMPLATE_KDL)
    };
    let manifest = template.replace("@ID@", &id).replace("@NAME@", name);
    std::fs::write(dir.join(manifest_file), manifest)
        .map_err(|e| format!("写 {manifest_file} 失败: {e}"))?;
    std::fs::write(dir.join("main.rhai"), TEMPLATE_RHAI)
        .map_err(|e| format!("写 main.rhai 失败: {e}"))?;
    Ok(Scaffold { id, manifest_file })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scaffolds_kdl_by_default_and_toml_on_request() {
        let tmp = tempfile::tempdir().unwrap();

        let kdl = tmp.path().join("kdl-plugin");
        let made = new_plugin(&kdl, ScaffoldOptions::default()).unwrap();
        assert_eq!(
            made,
            Scaffold {
                id: "kdl-plugin".into(),
                manifest_file: pluginkit::MANIFEST_KDL_FILE,
            }
        );
        let (_, manifest) = pluginkit::manifest::read_dir_manifest(&kdl).unwrap();
        assert_eq!(manifest.id, "kdl-plugin");
        assert_eq!(manifest.name, "kdl-plugin");
        assert!(kdl.join("main.rhai").is_file());
        assert!(!kdl.join(pluginkit::MANIFEST_FILE).exists());

        let toml = tmp.path().join("toml-plugin");
        let made = new_plugin(
            &toml,
            ScaffoldOptions {
                toml: true,
                ..ScaffoldOptions::default()
            },
        )
        .unwrap();
        assert_eq!(made.manifest_file, pluginkit::MANIFEST_FILE);
        assert!(toml.join(pluginkit::MANIFEST_FILE).is_file());
        assert!(!toml.join(pluginkit::MANIFEST_KDL_FILE).exists());
        assert_eq!(
            pluginkit::manifest::read_dir_manifest(&toml).unwrap().1.id,
            "toml-plugin"
        );
    }

    #[test]
    fn explicit_id_and_name_replace_the_dir_name() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("My Plugin");
        let made = new_plugin(
            &dir,
            ScaffoldOptions {
                id: Some("renamed"),
                name: Some("改名插件"),
                ..ScaffoldOptions::default()
            },
        )
        .unwrap();
        assert_eq!(made.id, "renamed");
        let (_, manifest) = pluginkit::manifest::read_dir_manifest(&dir).unwrap();
        assert_eq!(
            (manifest.id.as_str(), manifest.name.as_str()),
            ("renamed", "改名插件")
        );
        // 缺省 id 由目录名合法化
        let dir = tmp.path().join("My-Plugin");
        assert_eq!(
            new_plugin(&dir, ScaffoldOptions::default()).unwrap().id,
            "my-plugin"
        );
    }

    #[test]
    fn refuses_existing_dirs_sibling_ids_and_illegal_ids_unless_forced() {
        let tmp = tempfile::tempdir().unwrap();
        let first = tmp.path().join("plugins/first");
        new_plugin(&first, ScaffoldOptions::default()).unwrap();

        let err = new_plugin(&first, ScaffoldOptions::default()).unwrap_err();
        assert!(err.contains("目录已存在"), "{err}");
        new_plugin(
            &first,
            ScaffoldOptions {
                force: true,
                ..ScaffoldOptions::default()
            },
        )
        .unwrap();

        let clash = tmp.path().join("plugins/other");
        let err = new_plugin(
            &clash,
            ScaffoldOptions {
                id: Some("first"),
                ..ScaffoldOptions::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("已被同级插件占用"), "{err}");
        assert!(!clash.exists(), "被拒时不留目录");

        let err = new_plugin(
            &tmp.path().join("bad-id"),
            ScaffoldOptions {
                id: Some("Bad Id"),
                ..ScaffoldOptions::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("非法插件 id"), "{err}");
        // 目录名合法化不出任何 id
        let err = new_plugin(&tmp.path().join("---"), ScaffoldOptions::default()).unwrap_err();
        assert!(err.contains("无法从目录名"), "{err}");
    }

    #[test]
    fn legalize_id_folds_case_and_punctuation() {
        assert_eq!(legalize_id("Game Shelf.v2"), "game-shelf-v2");
        assert_eq!(legalize_id("---"), "");
        assert_eq!(legalize_id(&"a".repeat(80)).len(), 64);
    }

    #[test]
    fn manifest_line_id_reads_both_syntaxes() {
        assert_eq!(manifest_line_id("id = \"cli-demo\""), Some("cli-demo"));
        assert_eq!(manifest_line_id("id \"cli-demo\" # 注释"), Some("cli-demo"));
        assert_eq!(manifest_line_id("id=\"cli-demo\""), Some("cli-demo"));
        assert_eq!(manifest_line_id("description \"my id\""), None);
        assert_eq!(manifest_line_id("idx = \"a\""), None);
    }
}
