//! devtools P2 API 回归：上次错误/熔断计数/存储检查器
//! （docs/plugin-system/prd/plugin-devtools.md）。

use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};

fn manifest() -> String {
    r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["commands", "storage"]
"#
    .to_string()
}

#[test]
fn error_tracking_and_storage_checker() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let script = r#"
fn plugin_init() {
    register_command("boom", "do_boom");
    register_command("fill", "do_fill");
}
fn do_boom() { throw "bad thing"; }
fn do_fill() { storage_set("k1", "v1"); storage_set("k2", 42); }
"#;
    h.load_source(&manifest(), script).unwrap();

    // 初始无错误
    assert!(h.last_error_of("demo").is_none());
    assert_eq!(h.error_count_of("demo"), 0);

    // 存储检查器：读全量（按键排序）/ 删单键 / 清空
    h.call_command("fill", &[]).unwrap();
    let rows = h.plugin_storage("demo");
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].0, "k1");
    assert!(h.delete_storage_key("demo", "k1"));
    assert!(!h.delete_storage_key("demo", "k1")); // 二次删 = false
    assert_eq!(h.plugin_storage("demo").len(), 1);
    assert_eq!(h.clear_plugin_storage("demo"), 1);
    assert_eq!(h.plugin_storage("demo").len(), 0);

    // 运行错误：全文（含行号）与窗口计数
    let _ = h.call_command("boom", &[]).unwrap_err();
    let last = h.last_error_of("demo").unwrap();
    assert!(last.contains("bad thing"), "上次错误应含消息，实际: {last}");
    assert!(last.contains("line"), "上次错误应含行号，实际: {last}");
    assert_eq!(h.error_count_of("demo"), 1);
    assert_eq!(h.breaker_max_errors(), 5);

    // 重载后错误状态清零
    let script2 = script.replace("throw \"bad thing\";", "1;");
    h.reload_script("demo", &script2).unwrap();
    assert!(h.last_error_of("demo").is_none());
    assert_eq!(h.error_count_of("demo"), 0);
}
