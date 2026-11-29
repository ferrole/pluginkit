//! 生命周期钩子：禁用通知 `plugin_disable`、版本迁移 `plugin_migrate`。

use pluginkit::{BreakerConfig, PluginHost, PluginState, SandboxPolicy};
use serde_json::json;
use std::time::Duration;

fn manifest(version: &str) -> String {
    format!(
        "id = \"demo\"\nname = \"Demo\"\nversion = \"{version}\"\npermissions = [\"commands\", \"storage\"]\n"
    )
}

const COUNTER: &str = r#"
let n = 0;
fn plugin_init() { register_command("inc", "do_inc"); }
fn do_inc() { n += 1; n; }
fn plugin_disable(reason) {
    storage_set("saved", n);
    storage_set("reason", reason);
}
"#;

fn storage(host: &PluginHost, key: &str) -> serde_json::Value {
    host.plugin_storage("demo")
        .into_iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v)
        .unwrap_or(serde_json::Value::Null)
}

/// 手动禁用前调 plugin_disable：插件把内存里的状态存进 storage。
#[test]
fn plugin_disable_runs_on_manual_disable() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(&manifest("0.1.0"), COUNTER).unwrap();
    host.call_command("inc", &[]).unwrap();
    host.call_command("inc", &[]).unwrap();
    host.disable("demo", "用户关掉的").unwrap();
    assert_eq!(storage(&host, "saved"), json!(2));
    assert_eq!(storage(&host, "reason"), json!("用户关掉的"));
}

/// 熔断自动禁用前同样通知。
#[test]
fn plugin_disable_runs_on_breaker() {
    let host = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 2,
            window: Duration::from_secs(60),
        },
    );
    host.load_source(
        &manifest("0.1.0"),
        r#"
fn plugin_init() { register_command("boom", "do_boom"); }
fn do_boom() { throw "boom"; }
fn plugin_disable(reason) {
    storage_set("disabled", storage_get_or("disabled", 0) + 1);
    storage_set("reason", reason);
}
"#,
    )
    .unwrap();
    assert!(host.call_plugin_fn("demo", "do_boom", &[]).is_err());
    assert!(storage(&host, "disabled").is_null(), "还没熔断，不该通知");
    assert!(host.call_plugin_fn("demo", "do_boom", &[]).is_err());
    assert!(matches!(
        host.plugin_state("demo"),
        Some(PluginState::Disabled { .. })
    ));
    assert_eq!(storage(&host, "disabled"), json!(1));
    assert!(storage(&host, "reason").as_str().unwrap().contains("熔断"));
}

/// plugin_disable 出错不影响禁用。
#[test]
fn plugin_disable_failure_does_not_block_disable() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(
        &manifest("0.1.0"),
        r#"
fn plugin_init() { register_command("go", "do_go"); }
fn do_go() { 1; }
fn plugin_disable(reason) { throw "nope"; }
"#,
    )
    .unwrap();
    host.disable("demo", "x").unwrap();
    assert!(matches!(
        host.plugin_state("demo"),
        Some(PluginState::Disabled { .. })
    ));
    assert!(host.registry_snapshot().command("go").is_none());
}

/// 首次加载 from 是 `()`；版本没变不再调；版本变了带旧版本号。
#[test]
fn plugin_migrate_runs_on_first_load_and_version_change() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let script = r#"
fn plugin_migrate(from) {
    storage_set("runs", storage_get_or("runs", 0) + 1);
    if is_nil(from) { storage_set("from", "first-install"); } else { storage_set("from", from); }
}
fn f() { 1; }
"#;
    host.load_source(&manifest("0.1.0"), script).unwrap();
    assert_eq!(storage(&host, "runs"), json!(1));
    assert_eq!(storage(&host, "from"), json!("first-install"));

    host.unload("demo").unwrap();
    host.load_source(&manifest("0.1.0"), script).unwrap();
    assert_eq!(storage(&host, "runs"), json!(1), "版本没变，不该再调");

    host.unload("demo").unwrap();
    host.load_source(&manifest("0.2.0"), script).unwrap();
    assert_eq!(storage(&host, "runs"), json!(2));
    assert_eq!(storage(&host, "from"), json!("0.1.0"));
}

/// 迁移出错的插件不上架。
#[test]
fn failed_migration_blocks_load() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let err = host
        .load_source(
            &manifest("0.1.0"),
            r#"
fn plugin_migrate(from) { throw "bad schema"; }
fn plugin_init() { register_command("go", "do_go"); }
fn do_go() { 1; }
"#,
        )
        .unwrap_err();
    assert!(err.to_string().contains("plugin_migrate 失败"), "{err}");
    assert!(host.plugin_ids().is_empty());
    assert!(host.registry_snapshot().command("go").is_none());
}

/// 没定义 plugin_migrate 的插件不写保留键，行为与之前一致。
#[test]
fn plugin_without_migrate_hook_is_untouched() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(
        &manifest("0.1.0"),
        "fn plugin_init() { register_command(\"go\", \"do_go\"); }\nfn do_go() { 1; }",
    )
    .unwrap();
    assert!(host.plugin_storage("demo").is_empty());
}
