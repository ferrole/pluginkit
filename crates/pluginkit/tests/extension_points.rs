//! 扩展点模型：插件撤销自己的登记（`unregister_*`）；宿主自定义扩展点
//! 种类要求多个权限、按 schema 校验 `opts`。

use pluginkit::{BreakerConfig, ExtensionKind, HostDescriptor, PluginHost, SandboxPolicy, registry};
use serde_json::json;

fn load(host: &PluginHost, id: &str, permissions: &[&str], script: &str) {
    let permissions = permissions
        .iter()
        .map(|p| format!("\"{p}\""))
        .collect::<Vec<_>>()
        .join(", ");
    let manifest = format!("id = \"{id}\"\nname = \"{id}\"\npermissions = [{permissions}]\n");
    host.load_source(&manifest, script).unwrap();
}

const PERMS: &[&str] = &[
    "commands",
    "menu",
    "tray",
    "panel",
    "modal",
    "page",
    "chrome",
    "hooks",
    "library",
    "ui",
];

/// 两个插件用同一份脚本登记同一批名字：b 的都被改成 `<名字>@b`。撤销的
/// 动作写在脚本自己的命令里，和登记在同一个插件的同一次装载里。
fn two_plugins() -> PluginHost {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let script = r#"
fn plugin_init() {
    register_command("go", "unused");
    register_panel("p", "unused", "right");
    register_modal("m", "标题", "unused");
    register_page("pg", "标题", "unused");
    register_menu("工具/清理", "unused");
    register_context_menu("打开", "unused");
    register_tray_item("状态/退出", "unused");
    register_game_chrome("shell", "unused");
    register_library_view("arcade", "街机厅", "unused");
    register_hook("startup", "unused");
    register_command("cleanup", "cleanup");
    register_command("swap", "swap");
}
fn unused() { (); }
fn cleanup() {
    #{ cmd: unregister_command("go"),
       foreign_cmd: unregister_command("go@b"),
       panel: unregister_panel("p"),
       foreign_panel: unregister_panel("p@b"),
       modal: unregister_modal("m"),
       page: unregister_page("pg"),
       menu: unregister_menu("工具/清理", "unused"),
       other_menu: unregister_menu("工具/别的", "unused"),
       tray: unregister_tray_item("状态/退出", "unused"),
       context: unregister_context_menu("打开", "unused"),
       chrome: unregister_game_chrome("shell"),
       library_view: unregister_library_view("arcade"),
       hooks: unregister_hook("startup", "unused"),
       missing: unregister_command("never-registered") }
}
fn swap() {
    let freed = unregister_command("go");
    register_command("go", "again");
    freed
}
fn again() { "again"; }
"#;
    load(&host, "a", PERMS, script);
    load(&host, "b", PERMS, script);
    host
}

#[test]
fn unregister_removes_only_the_plugins_own_registrations() {
    let host = two_plugins();
    assert_eq!(host.registry_snapshot().command("go").unwrap().plugin_id, "a");

    let result = host.call_command("cleanup", &[]).unwrap();
    let yes = json!(true);
    for key in [
        "cmd",
        "panel",
        "modal",
        "page",
        "menu",
        "tray",
        "context",
        "chrome",
        "library_view",
    ] {
        assert_eq!(result[key], yes, "{key}: {result}");
    }
    for key in ["foreign_cmd", "foreign_panel", "other_menu", "missing"] {
        assert_eq!(result[key], json!(false), "{key}: {result}");
    }
    assert_eq!(result["hooks"], json!(1));

    // a 的都没了，b 的原样保留
    let registry = host.registry_snapshot();
    assert!(registry.command("go").is_none());
    assert!(registry.command("go@b").is_some_and(|e| e.plugin_id == "b"));
    assert!(registry.panels().iter().all(|p| p.plugin_id == "b" && p.id == "p@b"));
    assert!(registry.modals().iter().all(|m| m.plugin_id == "b" && m.id == "m@b"));
    assert!(registry.pages().iter().all(|p| p.plugin_id == "b" && p.id == "pg@b"));
    assert!(registry.menus().iter().all(|m| m.plugin_id == "b"));
    assert!(registry.context_menus().iter().all(|m| m.plugin_id == "b"));
    assert!(registry.game_chromes().iter().all(|c| c.plugin_id == "b"));
    assert!(registry.library_views().iter().all(|v| v.plugin_id == "b"));
    assert!(registry.hooks_for("startup").iter().all(|h| h.plugin_id == "b"));
}

#[test]
fn a_freed_name_can_be_registered_again_by_the_plugin_that_freed_it() {
    let host = two_plugins();
    assert_eq!(host.call_command("swap", &[]).unwrap(), json!(true));
    // 空出来的短名归重新登记的人；b 的 `go@b` 不会改名回去
    assert_eq!(host.call_command("go", &[]).unwrap(), json!("again"));
    assert_eq!(host.registry_snapshot().command("go@b").unwrap().plugin_id, "b");
}

#[test]
fn unregister_needs_the_same_permission_as_register() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    load(
        &host,
        "bare",
        &["commands"],
        r#"
fn plugin_init() { register_command("attempt", "attempt"); }
fn attempt() { unregister_panel("whatever"); }
"#,
    );
    let err = host.call_command("attempt", &[]).unwrap_err().to_string();
    assert!(err.contains("unregister_panel"), "{err}");
    assert!(err.contains("\"panel\""), "{err}");
}

fn route_kind() -> ExtensionKind {
    ExtensionKind {
        name: "route".into(),
        permissions: vec!["commands".into()],
        opts_schema: Some(json!({
            "type": "object",
            "required": ["pattern"],
            "properties": { "pattern": { "type": "string" }, "priority": { "type": "integer" } },
            "additionalProperties": false
        })),
        description: "库页的路由入口".into(),
    }
}

#[test]
fn unregister_extension_by_id_and_in_bulk() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("route", "commands");
    let script = r#"
fn plugin_init() {
    register_extension("route", "on_route", #{});
    register_extension("route", "on_route", #{});
    register_extension("route", "a", "on_route", #{});
    register_extension("route", "b", "on_route", #{});
    register_command("cleanup", "cleanup");
    register_command("unknown", "unknown");
}
fn on_route() { (); }
fn cleanup() {
    #{ by_id: unregister_extension("route", "a"),
       anonymous: unregister_extension("route", ""),
       rest: unregister_extensions("route"),
       nothing_left: unregister_extensions("route") }
}
fn unknown() { unregister_extension("nope", "a"); }
"#;
    load(&host, "a", &["commands"], script);
    load(&host, "b", &["commands"], script);
    assert_eq!(host.extensions_of("route").len(), 8);

    let result = host.call_command("cleanup", &[]).unwrap();
    assert_eq!(
        result,
        json!({ "by_id": 1, "anonymous": 0, "rest": 3, "nothing_left": 0 })
    );
    let left: Vec<(String, String)> = host
        .extensions_of("route")
        .into_iter()
        .map(|e| (e.plugin_id, e.id))
        .collect();
    assert_eq!(
        left,
        [
            ("b".to_string(), String::new()),
            ("b".to_string(), String::new()),
            ("b".to_string(), "a@b".to_string()),
            ("b".to_string(), "b@b".to_string()),
        ]
    );
    let err = host.call_command("unknown", &[]).unwrap_err().to_string();
    assert!(err.contains("未知的扩展点种类 \"nope\""), "{err}");
}

#[test]
fn extension_kind_requires_every_permission() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind_with(ExtensionKind {
        name: "view".into(),
        permissions: vec!["library".into(), "ui".into()],
        opts_schema: None,
        description: String::new(),
    })
    .unwrap();
    let script = r#"
fn plugin_init() { register_command("attempt", "attempt"); }
fn attempt() { register_extension("view", "v", "unused", #{}); }
fn unused() { (); }
"#;
    load(&host, "half", &["commands", "library"], script);
    let err = host.call_command("attempt", &[]).unwrap_err().to_string();
    assert!(err.contains("需要权限 [\"ui\"]"), "只报缺的那一个: {err}");

    // 清单申请了、宿主没授予：同样的报错
    load(&host, "denied", &["commands", "library", "ui"], script);
    host.set_plugin_grants(
        "denied",
        Some(["commands".to_string(), "library".into()].into_iter().collect()),
    )
    .unwrap();
    let err = host.call_command("attempt", &[]).unwrap_err().to_string();
    assert!(err.contains("需要权限 [\"ui\"]"), "{err}");
}

#[test]
fn extension_kind_validates_opts_against_its_schema() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind_with(route_kind()).unwrap();
    load(
        &host,
        "a",
        &["commands"],
        r#"
fn plugin_init() {
    register_command("ok", "ok");
    register_command("missing", "missing");
    register_command("extra", "extra");
    register_command("typed", "typed");
}
fn ok() { register_extension("route", "r1", "unused", #{ pattern: "/a", priority: 1 }); }
fn missing() { register_extension("route", "r2", "unused", #{}); }
fn extra() { register_extension("route", "r3", "unused", #{ pattern: "/a", other: 1 }); }
fn typed() { register_extension("route", "r4", "unused", #{ pattern: "/a", priority: "high" }); }
fn unused() { (); }
"#,
    );
    assert_eq!(host.call_command("ok", &[]).unwrap(), json!("r1"));
    for (command, expected) in [
        ("missing", "缺少必填项 pattern"),
        ("extra", "opts.other 不在 schema 里"),
        ("typed", "opts.priority 应为 integer，实际是 string"),
    ] {
        let err = host.call_command(command, &[]).unwrap_err().to_string();
        assert!(err.contains(expected), "{command}: {err}");
    }
    let opts: Vec<_> = host
        .extensions_of("route")
        .iter()
        .map(|e| e.opts.clone())
        .collect();
    assert_eq!(opts, [json!({ "pattern": "/a", "priority": 1 })]);

    // 登记过的种类可以查到
    assert_eq!(host.extension_kinds(), [route_kind()]);
    // 不支持的 schema、空名字、没写权限：登记被拒，种类不留下
    let rejected = [
        ExtensionKind {
            name: "bad".into(),
            opts_schema: Some(json!({ "type": "object", "minLength": 3 })),
            ..route_kind()
        },
        ExtensionKind {
            name: " ".into(),
            ..route_kind()
        },
        ExtensionKind {
            name: "no-perm".into(),
            permissions: Vec::new(),
            ..route_kind()
        },
    ];
    for kind in rejected {
        assert!(host.register_extension_kind_with(kind).is_err());
    }
    assert_eq!(host.extension_kinds(), [route_kind()]);
}

#[test]
fn descriptor_declares_extension_kinds() {
    let descriptor = HostDescriptor::parse(
        r#"
[[extension_kinds]]
name = "route"
permission = "commands"
description = "库页的路由入口"

[extension_kinds.opts_schema]
type = "object"
required = ["pattern"]

[extension_kinds.opts_schema.properties]
pattern = { type = "string" }

[[extension_kinds]]
name = "view"
permissions = ["library", "ui"]
"#,
    )
    .unwrap();
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.install_host_descriptor(&descriptor);
    let kinds = host.extension_kinds();
    assert_eq!(
        kinds
            .iter()
            .map(|k| (k.name.as_str(), k.permissions.clone()))
            .collect::<Vec<_>>(),
        [
            ("route", vec!["commands".to_string()]),
            ("view", vec!["library".to_string(), "ui".to_string()])
        ]
    );
    assert_eq!(kinds[0].description, "库页的路由入口");
    assert_eq!(
        kinds[0].opts_schema,
        Some(json!({
            "type": "object",
            "required": ["pattern"],
            "properties": { "pattern": { "type": "string" } }
        }))
    );

    // 描述文件里没写 schema 的种类不校验 opts
    load(
        &host,
        "a",
        &["commands", "library", "ui"],
        r#"
fn plugin_init() {
    register_extension("view", "v", "unused", #{ anything: 1 });
    register_extension("route", "r", "unused", #{ pattern: "/a" });
}
fn unused() { (); }
"#,
    );
    assert_eq!(host.extensions_of("view")[0].opts, json!({ "anything": 1 }));
    assert_eq!(host.extensions_of("route")[0].opts, json!({ "pattern": "/a" }));

    for (src, expected) in [
        (
            "[[extension_kinds]]\nname = \"x\"\n",
            "扩展点种类 \"x\" 没写权限",
        ),
        (
            "[[extension_kinds]]\nname = \"x\"\npermission = \"p\"\nopts_schema = { minLength = 3 }",
            "opts_schema 里的 \"minLength\" 不受支持",
        ),
        (
            "[[extension_kinds]]\nname = \"x\"\npermission = \"p\"\n\n[[extension_kinds]]\nname = \"x\"\npermission = \"p\"\n",
            "扩展点种类 \"x\" 声明了两次",
        ),
        (
            "[[extension_kinds]]\nname = \" \"\npermission = \"p\"\n",
            "name 不能为空",
        ),
    ] {
        let err = HostDescriptor::parse(src).unwrap_err();
        assert!(err.contains(expected), "{src:?}: {err}");
    }
}

#[test]
fn registry_removals_distinguish_menus_from_tray_items() {
    let mut r = registry::Registry::new();
    for tray in [false, true] {
        r.add_menu(registry::MenuEntry {
            plugin_id: "a".into(),
            path: "p".into(),
            fn_name: "f".into(),
            tray,
        });
    }
    // 托盘项和菜单项即使 path、函数名相同也互不相干
    assert!(r.remove_menu("a", "p", "f", false));
    assert!(!r.remove_menu("a", "p", "f", false));
    assert_eq!(r.menus().len(), 1);
    assert!(r.menus()[0].tray);
    // 别的插件摘不掉
    assert!(!r.remove_menu("b", "p", "f", true));
    assert!(r.remove_menu("a", "p", "f", true));
    assert!(r.menus().is_empty());
}
