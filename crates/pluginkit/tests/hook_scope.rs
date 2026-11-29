//! 钩子事件的投递范围：广播事件发给全部订阅者；定向事件只投给归属插件，
//! `call_hook` 拒绝广播定向事件。

use pluginkit::{BreakerConfig, HookScope, PluginHost, SandboxPolicy};
use serde_json::json;

const SCRIPT: &str = r#"
fn plugin_init() {
    register_hook("ping", "on_ping");
    register_hook("ui_event", "on_ui_event");
    register_hook("custom", "on_custom");
}
fn on_ping(payload) { storage_set("ping", payload.n); }
fn on_ui_event(ev) { storage_set("ui", `${ev.panel}:${ev.control}`); }
fn on_custom(payload) { storage_set("custom", payload.x); }
fn ping() { storage_get_or("ping", "unset"); }
fn ui() { storage_get_or("ui", "unset"); }
fn custom() { storage_get_or("custom", "unset"); }
"#;

fn host_with(plugins: &[&str]) -> PluginHost {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    for id in plugins {
        host.load_source(
            &format!("id = \"{id}\"\nname = \"{id}\"\npermissions = [\"hooks\", \"storage\"]\n"),
            SCRIPT,
        )
        .unwrap();
    }
    host
}

fn got(host: &PluginHost, plugin: &str, fn_name: &str) -> serde_json::Value {
    host.call_plugin_fn(plugin, fn_name, &[]).unwrap()
}

#[test]
fn broadcast_event_reaches_every_subscriber() {
    let host = host_with(&["a", "b"]);
    let outcomes = host.call_hook("ping", json!({ "n": 7 }));
    assert_eq!(outcomes.len(), 2);
    assert_eq!(got(&host, "a", "ping"), json!(7));
    assert_eq!(got(&host, "b", "ping"), json!(7));
}

#[test]
fn addressed_event_reaches_only_the_target_plugin() {
    let host = host_with(&["a", "b"]);
    let payload = json!({ "panel": "a-main", "control": "go", "kind": { "kind": "Click" } });
    let outcomes = host.call_hook_to("a", "ui_event", payload.clone());
    assert_eq!(outcomes.len(), 1);
    assert_eq!(outcomes[0].plugin_id, "a");
    assert_eq!(got(&host, "a", "ui"), json!("a-main:go"));
    assert_eq!(got(&host, "b", "ui"), json!("unset"), "b 不该收到 a 的界面事件");

    let outcomes = host.call_hook_to("b", "ui_event", payload);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(got(&host, "b", "ui"), json!("a-main:go"));
}

#[test]
fn addressed_event_refuses_broadcast() {
    let host = host_with(&["a", "b"]);
    assert_eq!(host.hook_scope("ui_event"), Some(HookScope::Addressed));
    assert_eq!(host.hook_scope("startup"), Some(HookScope::Broadcast));
    assert_eq!(host.hook_scope("not_an_event"), None);
    let outcomes = host.call_hook("ui_event", json!({ "panel": "a-main", "control": "go" }));
    assert!(outcomes.is_empty());
    assert_eq!(got(&host, "a", "ui"), json!("unset"));
    assert_eq!(got(&host, "b", "ui"), json!("unset"));
}

#[test]
fn call_hook_to_skips_missing_or_inactive_plugins() {
    let host = host_with(&["a", "b"]);
    let payload = json!({ "panel": "p", "control": "c" });
    assert!(host.call_hook_to("ghost", "ui_event", payload.clone()).is_empty());
    host.disable("a", "测试").unwrap();
    assert!(host.call_hook_to("a", "ui_event", payload).is_empty());
    assert!(host.plugin_storage("a").is_empty(), "未启用的插件不该收到事件");
}

#[test]
fn declared_event_sets_scope_and_counts_as_known() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    assert_eq!(host.hook_scope("custom"), None);
    host.declare_hook_event("custom", HookScope::Addressed);
    host.load_source(
        "id = \"a\"\nname = \"a\"\npermissions = [\"hooks\", \"storage\"]\n",
        SCRIPT,
    )
    .unwrap();
    host.load_source(
        "id = \"b\"\nname = \"b\"\npermissions = [\"hooks\", \"storage\"]\n",
        SCRIPT,
    )
    .unwrap();
    // 登记过的事件 register_hook 不告警
    assert!(
        host.take_logs()
            .iter()
            .all(|log| !log.message.contains("hook 事件 \"custom\""))
    );
    assert!(host.call_hook("custom", json!({ "x": 1 })).is_empty());
    host.call_hook_to("b", "custom", json!({ "x": 2 }));
    assert_eq!(got(&host, "a", "custom"), json!("unset"));
    assert_eq!(got(&host, "b", "custom"), json!(2));

    // 重复登记覆盖范围：改回广播后 call_hook 发给全部订阅者
    host.declare_hook_event("custom", HookScope::Broadcast);
    assert_eq!(host.call_hook("custom", json!({ "x": 3 })).len(), 2);
    assert_eq!(got(&host, "a", "custom"), json!(3));
}

#[test]
fn host_events_added_as_known_default_to_broadcast() {
    let host = host_with(&["a"]);
    host.add_known_hook_events(&["late_event"]);
    assert_eq!(host.hook_scope("late_event"), Some(HookScope::Broadcast));
    // set_known_hook_events 不覆盖已登记的定向范围
    host.set_known_hook_events(vec!["ui_event".to_string()]);
    assert_eq!(host.hook_scope("ui_event"), Some(HookScope::Addressed));
}

#[test]
fn all_hooks_of_the_target_run_in_registration_order() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(
        "id = \"a\"\nname = \"a\"\npermissions = [\"hooks\"]\n",
        r#"
fn plugin_init() {
    register_hook("ping", "first");
    register_hook("ping", "second");
}
fn first(payload) { payload.n * 10 }
fn second(payload) { payload.n * 100 }
"#,
    )
    .unwrap();
    let outcomes = host.call_hook_to("a", "ping", json!({ "n": 1 }));
    assert_eq!(
        outcomes
            .iter()
            .map(|o| o.result.as_ref().unwrap().clone())
            .collect::<Vec<_>>(),
        vec![json!(10), json!(100)]
    );
}
