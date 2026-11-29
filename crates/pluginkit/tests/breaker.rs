//! 插件级熔断与熔断策略：哪些错误计入由宿主决定；熔断后可自动恢复
//! （半开），冷却随连续熔断次数退避。
//!
//! 这里的调用都不带归属（直接 `call_plugin_fn`），出错按整个插件计。
//! 带归属的调用（命令、界面、hook 事件）只停出错的那个扩展点，见
//! `breaker_sites.rs`。

use std::sync::Arc;
use std::time::Duration;

use pluginkit::{
    BreakerConfig, BreakerPolicy, ExponentialRecovery, PluginError, PluginHost, PluginState,
    SandboxPolicy,
};

const MANIFEST: &str = "id = \"p\"\nname = \"p\"\npermissions = [\"commands\", \"storage\"]\n";

const SCRIPT: &str = r#"
fn plugin_init() {
    register_command("boom", "do_boom");
    register_command("ok", "do_ok");
}
fn do_boom() { throw "boom"; }
fn do_ok() { 1; }
"#;

/// 窗口 5 秒（默认 60 秒太长，退避清零的测试等不起），`base` 是自动恢复
/// 的基础冷却；None = 默认策略，不自动恢复。
fn host(max_errors: usize, base: Option<Duration>) -> PluginHost {
    let host = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors,
            window: Duration::from_secs(5),
        },
    );
    if let Some(base) = base {
        host.set_breaker_policy(Arc::new(ExponentialRecovery::new(base)));
    }
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host
}

fn is_disabled(host: &PluginHost) -> bool {
    matches!(host.plugin_state("p"), Some(PluginState::Disabled { .. }))
}

/// 冷却 50ms：等 80ms 一定到期，等 20ms 一定没到。
const BASE: Duration = Duration::from_millis(50);

#[test]
fn default_policy_never_recovers() {
    let host = host(1, None);
    assert!(host.call_plugin_fn("p", "do_boom", &[]).is_err());
    assert!(is_disabled(&host));
    std::thread::sleep(Duration::from_millis(80));
    host.poll_tasks();
    assert!(is_disabled(&host), "默认策略：只能等宿主手动 enable");
    assert!(host.call_plugin_fn("p", "do_ok", &[]).is_err());
}

/// 冷却结束后 poll_tasks 恢复插件：重新登记扩展点，发 Enabled 事件。
/// 连续第二次熔断的冷却翻倍。
#[test]
fn recovers_after_cooldown_with_backoff() {
    let host = host(1, Some(BASE));
    host.call_plugin_fn("p", "do_boom", &[]).unwrap_err();
    host.drain_events();

    std::thread::sleep(Duration::from_millis(20));
    host.poll_tasks();
    assert!(is_disabled(&host), "冷却没到不该恢复");
    assert!(host.call_plugin_fn("p", "do_ok", &[]).is_err());

    std::thread::sleep(Duration::from_millis(80));
    host.poll_tasks();
    assert!(!is_disabled(&host));
    assert_eq!(host.call_command("ok", &[]).unwrap(), serde_json::json!(1));
    assert!(
        host.drain_events()
            .iter()
            .any(|e| matches!(e, pluginkit::HostEvent::Enabled { .. }))
    );

    // 第二次熔断：冷却 100ms，80ms 时还没到
    host.call_plugin_fn("p", "do_boom", &[]).unwrap_err();
    std::thread::sleep(Duration::from_millis(80));
    host.poll_tasks();
    assert!(is_disabled(&host), "第二次熔断的冷却应翻倍");
    std::thread::sleep(Duration::from_millis(60));
    host.poll_tasks();
    assert!(!is_disabled(&host));
}

/// 不泵任务的宿主：冷却到期后的第一次调用自己触发恢复。
#[test]
fn a_call_after_cooldown_triggers_recovery() {
    let host = host(1, Some(BASE));
    host.call_plugin_fn("p", "do_boom", &[]).unwrap_err();
    std::thread::sleep(Duration::from_millis(80));
    assert_eq!(
        host.call_plugin_fn("p", "do_ok", &[]).unwrap(),
        serde_json::json!(1)
    );
    assert_eq!(host.call_command("ok", &[]).unwrap(), serde_json::json!(1));
}

/// 恢复探测时初始化失败：插件留在禁用态，错误返回给触发恢复的调用。
#[test]
fn failed_probe_keeps_plugin_disabled() {
    let host = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 1,
            window: Duration::from_secs(5),
        },
    );
    host.set_breaker_policy(Arc::new(ExponentialRecovery::new(BASE)));
    host.load_source(
        "id = \"q\"\nname = \"q\"\npermissions = [\"commands\", \"storage\"]\n",
        r#"
fn plugin_disable(reason) { storage_set("broken", true); }
fn plugin_init() {
    if storage_get_or("broken", false) { throw "init broken"; }
    register_command("boom", "do_boom");
}
fn do_boom() { throw "boom"; }
fn ok() { 1; }
"#,
    )
    .unwrap();
    host.call_plugin_fn("q", "do_boom", &[]).unwrap_err();
    std::thread::sleep(Duration::from_millis(80));
    let err = host.call_plugin_fn("q", "ok", &[]).unwrap_err();
    assert!(err.to_string().contains("plugin_init 失败"), "{err}");
    assert!(matches!(
        host.plugin_state("q"),
        Some(PluginState::Disabled { .. })
    ));
}

/// 策略可以决定某类错误不计入：照常进 last_error，但不占熔断名额。
struct IgnoreTimeout;
impl BreakerPolicy for IgnoreTimeout {
    fn count(&self, _: &str, error: &PluginError) -> bool {
        !matches!(error, PluginError::Timeout { .. })
    }
}

#[test]
fn policy_decides_which_errors_count() {
    let script = r#"
fn plugin_init() { register_command("spin", "do_spin"); }
fn do_spin() { let x = 0; loop { x += 1; } }
"#;
    let policy = SandboxPolicy {
        call_timeout: Some(Duration::from_millis(20)),
        ..SandboxPolicy::default()
    };
    let breaker = BreakerConfig {
        max_errors: 2,
        window: Duration::from_secs(60),
    };

    let strict = PluginHost::new(policy.clone(), breaker.clone());
    strict.load_source(MANIFEST, script).unwrap();
    for _ in 0..2 {
        assert!(strict.call_plugin_fn("p", "do_spin", &[]).is_err());
    }
    assert!(is_disabled(&strict), "默认策略：超时也计入");

    let lenient = PluginHost::new(policy, breaker);
    lenient.set_breaker_policy(Arc::new(IgnoreTimeout));
    lenient.load_source(MANIFEST, script).unwrap();
    for _ in 0..5 {
        assert!(lenient.call_plugin_fn("p", "do_spin", &[]).is_err());
    }
    assert!(!is_disabled(&lenient), "策略不计入超时，不该熔断");
    assert!(lenient.last_error_of("p").is_some(), "错误照常记录");
}

#[test]
fn manual_disable_after_a_trip_is_not_recovered() {
    let host = host(1, Some(BASE));
    host.call_plugin_fn("p", "do_boom", &[]).unwrap_err();
    host.disable("p", "用户关掉的").unwrap();
    std::thread::sleep(Duration::from_millis(80));
    host.poll_tasks();
    match host.plugin_state("p") {
        Some(PluginState::Disabled { reason }) => assert_eq!(reason, "用户关掉的"),
        other => panic!("手动禁用的插件不该自动恢复: {other:?}"),
    }
    assert!(host.call_plugin_fn("p", "do_ok", &[]).is_err());
}

/// 恢复后健康运行满一个熔断窗口，退避清零：下一次熔断又从 base 起算。
#[test]
fn a_healthy_window_resets_the_backoff() {
    let host = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 1,
            window: Duration::from_millis(40),
        },
    );
    host.set_breaker_policy(Arc::new(ExponentialRecovery::new(BASE)));
    host.load_source(MANIFEST, SCRIPT).unwrap();

    host.call_plugin_fn("p", "do_boom", &[]).unwrap_err();
    std::thread::sleep(Duration::from_millis(80));
    host.poll_tasks();
    host.call_command("ok", &[]).unwrap();
    // 健康运行超过一个窗口（40ms）后再成功一次 → 连续熔断次数清零
    std::thread::sleep(Duration::from_millis(80));
    host.call_command("ok", &[]).unwrap();

    host.call_plugin_fn("p", "do_boom", &[]).unwrap_err();
    std::thread::sleep(Duration::from_millis(80));
    host.poll_tasks();
    assert!(
        !is_disabled(&host),
        "退避应已清零，这次冷却是 50ms 而不是 100ms"
    );
}

#[test]
fn exponential_recovery_doubles_up_to_its_cap() {
    let policy = ExponentialRecovery::new(Duration::from_millis(50));
    let at = |trips: u32| policy.recover_after("p", trips).unwrap();
    assert_eq!(at(1), Duration::from_millis(50));
    assert_eq!(at(2), Duration::from_millis(100));
    assert_eq!(at(4), Duration::from_millis(400));
    assert_eq!(at(40), Duration::from_millis(3200), "上限是 base 的 64 倍");
}
