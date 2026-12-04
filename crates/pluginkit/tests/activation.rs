//! 激活钩子 `plugin_enable` 和热重载回填内存状态。

use pluginkit::{BreakerConfig, PluginHost, PluginState, SandboxPolicy};
use serde_json::json;

const COUNTER: &str = r#"
let count = 10;
let inits = 0;
fn plugin_init() { inits += 1; }
fn plugin_enable() { register_command("bump", "bump"); }
fn bump() { count += 1; count; }
fn state() { #{ count: count, inits: inits }; }
"#;

const COUNTER_MANIFEST: &str = "id = \"p\"\nname = \"p\"\npermissions = [\"commands\"]\n";

#[test]
fn plugin_enable_runs_on_every_activation_and_manual_enable_keeps_memory_state() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(COUNTER_MANIFEST, COUNTER).unwrap();
    // 装载：plugin_init 之后就是 plugin_enable
    assert_eq!(
        h.call_plugin_fn("p", "state", &[]).unwrap(),
        json!({ "count": 10, "inits": 1 })
    );
    assert_eq!(h.call_command("bump", &[]).unwrap(), 11);

    h.disable("p", "维护").unwrap();
    assert!(h.registry_snapshot().is_empty());
    h.enable("p").unwrap();
    // 手动启用：内存状态留着，只调 plugin_enable 重新登记扩展点
    assert_eq!(
        h.call_plugin_fn("p", "state", &[]).unwrap(),
        json!({ "count": 11, "inits": 1 })
    );
    assert_eq!(h.call_command("bump", &[]).unwrap(), 12);
    assert_eq!(h.plugin_state("p"), Some(PluginState::Active));
}

#[test]
fn plugins_without_plugin_enable_still_restart_from_scratch() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        COUNTER_MANIFEST,
        r#"
let count = 10;
fn plugin_init() { register_command("bump", "bump"); }
fn bump() { count += 1; count; }
"#,
    )
    .unwrap();
    h.call_command("bump", &[]).unwrap();
    h.disable("p", "维护").unwrap();
    h.enable("p").unwrap();
    assert_eq!(h.call_command("bump", &[]).unwrap(), 11);
}

/// 熔断过的插件：手动启用也从头初始化，内存状态可能是出问题的原因。
#[test]
fn a_tripped_plugin_reinitializes_from_scratch_when_enabled_by_hand() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        COUNTER_MANIFEST,
        r#"
let count = 10;
let inits = 0;
fn plugin_init() { inits += 1; }
fn plugin_enable() { (); }
fn bump() { count += 1; count; }
fn boom() { throw "坏掉的状态"; }
fn state() { #{ count: count, inits: inits }; }
"#,
    )
    .unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    for _ in 0..5 {
        h.call_plugin_fn("p", "boom", &[]).unwrap_err();
    }
    assert!(matches!(
        h.plugin_state("p"),
        Some(PluginState::Disabled { .. })
    ));
    h.enable("p").unwrap();
    assert_eq!(
        h.call_plugin_fn("p", "state", &[]).unwrap(),
        json!({ "count": 10, "inits": 1 }),
        "从头初始化：内存状态清零，plugin_init 重跑"
    );
    assert_eq!(h.call_stats("p").unwrap().functions["plugin_init"].calls, 2);
}

#[test]
fn a_failing_plugin_enable_leaves_the_plugin_disabled() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    // 装载时失败：不上架
    let err = h
        .load_source(
            COUNTER_MANIFEST,
            "fn plugin_init() { (); }\nfn plugin_enable() { throw \"启用失败\"; }",
        )
        .unwrap_err();
    assert!(err.to_string().contains("plugin_enable 失败"), "{err}");

    h.load_source(
        COUNTER_MANIFEST,
        r#"
let armed = false;
fn plugin_init() { (); }
fn plugin_enable() {
    if armed { throw "启用失败"; }
    register_command("arm", "arm");
}
fn arm() { armed = true; }
"#,
    )
    .unwrap();
    h.call_command("arm", &[]).unwrap();
    h.disable("p", "维护").unwrap();
    let err = h.enable("p").unwrap_err();
    assert!(err.to_string().contains("plugin_enable 失败"), "{err}");
    assert!(matches!(
        h.plugin_state("p"),
        Some(PluginState::Disabled { .. })
    ));
    assert!(h.registry_snapshot().is_empty());
}

const STATEFUL: &str = r#"
let count = 0;
let text = "hello";
let list = [];
let limit = 99;
fn bump() { count += 1; list += [count]; }
fn show() { #{ count: count, text: text, list: list, limit: limit }; }
"#;

const STATEFUL_V2: &str = r#"
let count = 0;
let text = 123;
let list = [];
const limit = 1;
let extra = "新变量";
fn bump() { count += 1; list += [count]; }
fn show() { #{ count: count, text: text, list: list, limit: limit, extra: extra }; }
"#;

#[test]
fn hot_reload_restores_memory_state_into_the_new_version() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(COUNTER_MANIFEST, STATEFUL).unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    h.take_logs();
    h.reload_script("p", STATEFUL_V2).unwrap();
    // 同名、同类型的变量用旧值；类型变了的不回填，新变量用新脚本的初始值，
    // 常量以新代码为准
    assert_eq!(
        h.call_plugin_fn("p", "show", &[]).unwrap(),
        json!({ "count": 2, "text": 123, "list": [1, 2], "limit": 1, "extra": "新变量" })
    );
    assert!(
        h.take_logs()
            .iter()
            .any(|log| log.message.contains("回填了 2 个内存变量")),
    );

    // 普通的 load_* 不是热重载：内存状态从头开始
    h.load_source(COUNTER_MANIFEST, STATEFUL_V2).unwrap();
    assert_eq!(h.call_plugin_fn("p", "show", &[]).unwrap()["count"], 0);
}

#[test]
fn reload_restores_state_before_the_lifecycle_hooks_run() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        COUNTER_MANIFEST,
        r#"
let count = 0;
fn bump() { count += 1; }
"#,
    )
    .unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    // 新版本用钩子看回填后的状态：迁移和初始化拿得到旧值
    h.reload_script(
        "p",
        r#"
let count = 0;
fn plugin_migrate(from) { if count > 0 { log_info("迁移时 count = " + count); } }
fn plugin_init() { log_info("初始化时 count = " + count); }
"#,
    )
    .unwrap();
    let logs: Vec<String> = h
        .take_logs()
        .into_iter()
        .map(|log| log.message)
        .filter(|m| m.starts_with("迁移时") || m.starts_with("初始化时"))
        .collect();
    assert_eq!(logs, ["迁移时 count = 1", "初始化时 count = 1"]);
}

/// 熔断禁用的插件热重载后不回填：它的内存状态可能就是出问题的原因。
#[test]
fn reload_does_not_restore_the_state_of_a_tripped_plugin() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        COUNTER_MANIFEST,
        r#"
let count = 0;
fn bump() { count += 1; }
fn boom() { throw "坏掉的状态"; }
"#,
    )
    .unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    for _ in 0..5 {
        h.call_plugin_fn("p", "boom", &[]).unwrap_err();
    }
    h.reload_script(
        "p",
        "let count = 0;\nfn bump() { count += 1; }\nfn show() { count; }",
    )
    .unwrap();
    assert_eq!(h.call_plugin_fn("p", "show", &[]).unwrap(), 0);
}

#[test]
fn reload_from_dir_restores_state_too() {
    let dir = tempfile::tempdir().unwrap();
    let plugin = dir.path().join("p");
    std::fs::create_dir_all(&plugin).unwrap();
    std::fs::write(plugin.join("plugin.kdl"), "id \"p\"\nname \"p\"\n").unwrap();
    std::fs::write(
        plugin.join("main.rhai"),
        "let count = 0;\nfn bump() { count += 1; }\nfn show() { count; }",
    )
    .unwrap();
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_dir(&plugin).unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    std::fs::write(
        plugin.join("main.rhai"),
        "let count = 0;\nfn show() { count; }",
    )
    .unwrap();
    h.reload_from_dir(&plugin).unwrap();
    assert_eq!(h.call_plugin_fn("p", "show", &[]).unwrap(), 3);
}

/// 换授权集会清空内存状态、从头初始化：顶层、plugin_init、plugin_enable 都重跑。
#[test]
fn a_grants_change_reinitializes_from_scratch() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(COUNTER_MANIFEST, COUNTER).unwrap();
    h.call_plugin_fn("p", "bump", &[]).unwrap();
    h.set_plugin_grants("p", Some(["commands".to_string()].into()))
        .unwrap();
    assert_eq!(
        h.call_plugin_fn("p", "state", &[]).unwrap(),
        json!({ "count": 10, "inits": 1 })
    );
    assert_eq!(h.call_stats("p").unwrap().functions["plugin_init"].calls, 2);
    // plugin_enable 跑过：扩展点重新登记
    assert_eq!(h.call_command("bump", &[]).unwrap(), 11);
}

#[test]
fn restored_state_is_subject_to_the_state_budget() {
    let h = PluginHost::new(
        SandboxPolicy {
            max_state_bytes: 2000,
            ..SandboxPolicy::default()
        },
        BreakerConfig::default(),
    );
    let script = r#"
let blob = "";
fn grow(n) { let part = ""; for i in 0..n { part += "x"; } blob += part; }
fn size() { blob.len(); }
"#;
    h.load_source(COUNTER_MANIFEST, script).unwrap();
    for _ in 0..5 {
        h.call_plugin_fn("p", "grow", &[json!(300)]).unwrap();
    }
    assert_eq!(h.call_plugin_fn("p", "size", &[]).unwrap(), 1500);
    // 新版本的顶层多了一个大变量：加上回填的旧状态就超限了，装载失败
    let bigger = format!(
        "let blob = \"\";\nlet filler = \"{}\";\nfn size() {{ blob.len(); }}\n",
        "y".repeat(700)
    );
    let err = h.reload_script("p", &bigger).unwrap_err();
    assert!(
        err.to_string().contains("初始化失败: 内存状态超过上限"),
        "{err}"
    );
    assert!(h.plugin_state("p").is_none(), "不上架");
}
