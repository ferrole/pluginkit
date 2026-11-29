//! 按调用类型给墙钟时间片：`call_plugin_fn_with`。

use std::time::{Duration, Instant};

use pluginkit::{BreakerConfig, PluginError, PluginHost, SandboxPolicy};

const MANIFEST: &str = "id = \"p\"\nname = \"p\"\npermissions = [\"commands\"]\n";
const SCRIPT: &str = r#"
fn plugin_init() { register_command("spin", "do_spin"); }
fn do_spin() { let x = 0; loop { x += 1; } }
"#;

#[test]
fn per_call_timeout_overrides_the_policy() {
    // 策略给 5 秒；调用方只给 20ms
    let policy = SandboxPolicy {
        call_timeout: Some(Duration::from_secs(5)),
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    host.load_source(MANIFEST, SCRIPT).unwrap();
    let start = Instant::now();
    let err = host
        .call_plugin_fn_with("p", "do_spin", &[], Some(Duration::from_millis(20)))
        .unwrap_err();
    assert!(matches!(err, PluginError::Timeout { ms: 20 }), "{err:?}");
    assert!(start.elapsed() < Duration::from_secs(2));
}

#[test]
fn default_call_uses_the_policy_timeout() {
    let policy = SandboxPolicy {
        call_timeout: Some(Duration::from_millis(20)),
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    host.load_source(MANIFEST, SCRIPT).unwrap();
    let err = host.call_plugin_fn("p", "do_spin", &[]).unwrap_err();
    assert!(matches!(err, PluginError::Timeout { ms: 20 }), "{err:?}");
}
