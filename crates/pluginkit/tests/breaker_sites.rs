//! 按扩展点隔离熔断：带归属的调用（命令、界面、hook 事件）出错只停出错的
//! 那个扩展点，插件其余部分照常。不带归属的调用仍按整个插件计，见
//! `breaker.rs`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use pluginkit::{
    BreakerConfig, BreakerPolicy, ExponentialRecovery, HookScope, HostEvent, PluginError,
    PluginHost, PluginState, SandboxPolicy,
};

const MANIFEST: &str =
    "id = \"p\"\nname = \"p\"\npermissions = [\"commands\", \"hooks\", \"storage\"]\n";

const SCRIPT: &str = r#"
let hits = 0;
let acc = "";
let chunk = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
fn plugin_init() {
    register_command("boom", "doBoom");
    register_command("ok", "doOk");
    register_hook("ping", "onPing");
}
fn doBoom() { hits += 1; throw "boom"; }
fn doOk() { 1; }
fn hits() { hits; }
fn onPing(p) { hits += 1; throw "ping"; }
fn render() { hits += 1; throw "render"; }
fn grow(n) { for i in 0..n { acc += chunk; } }
"#;

const PANEL: &str = "面板 \"tools\"";

fn host(max_errors: usize) -> PluginHost {
    let host = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors,
            window: Duration::from_secs(5),
        },
    );
    host.declare_hook_event("ping", HookScope::Broadcast);
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host
}

/// 冷却 50ms：等 80ms 一定到期，等 20ms 一定没到。
const BASE: Duration = Duration::from_millis(50);

fn panel(host: &PluginHost) -> Result<serde_json::Value, PluginError> {
    host.call_plugin_fn_at("p", PANEL, "render", &[], None)
}

fn is_tripped(result: &Result<serde_json::Value, PluginError>, site: &str) -> bool {
    matches!(result, Err(PluginError::Tripped { target, .. }) if target == site)
}

#[test]
fn a_failing_site_trips_alone() {
    let host = host(3);
    for _ in 0..3 {
        assert!(matches!(panel(&host), Err(PluginError::Runtime(_))));
    }
    // 熔断后不再执行脚本：计数停在 3
    assert!(is_tripped(&panel(&host), PANEL), "{:?}", panel(&host));
    assert_eq!(host.call_plugin_fn("p", "hits", &[]).unwrap(), 3);
    assert_eq!(host.call_command("ok", &[]).unwrap(), 1);
    assert_eq!(host.plugin_state("p"), Some(PluginState::Active));

    let tripped = host.tripped_sites("p");
    assert_eq!(tripped.len(), 1);
    assert_eq!(tripped[0].0, PANEL);
    assert!(tripped[0].1.contains("3 次运行错误"), "{}", tripped[0].1);
    assert!(host
        .drain_events()
        .iter()
        .any(|e| matches!(e, HostEvent::SiteTripped { site, .. } if site == PANEL)));
    assert!(host.registry_snapshot().command("ok").is_some(), "登记不受影响");
}

/// 各扩展点分开计；一次成功不清零窗口，窗口内攒够次数照样熔断。
#[test]
fn sites_count_separately() {
    let host = host(3);
    for _ in 0..2 {
        panel(&host).unwrap_err();
        host.call_plugin_fn_at("p", "面板 \"other\"", "render", &[], None)
            .unwrap_err();
    }
    assert!(host.tripped_sites("p").is_empty(), "两个界面各错两次，都没到阈值");
    assert_eq!(host.site_error_count("p", PANEL), 2);
    assert_eq!(host.site_error_count("p", "面板 \"other\""), 2);
    assert_eq!(host.error_count_of("p"), 4, "扩展点的窗口计数并入插件的总数");

    host.call_plugin_fn_at("p", PANEL, "doOk", &[], None).unwrap();
    panel(&host).unwrap_err();
    let tripped = host.tripped_sites("p");
    assert_eq!(tripped.len(), 1, "窗口内三次出错，中间成功一次也要熔断");
    assert_eq!(tripped[0].0, PANEL);
}

#[test]
fn commands_are_sites() {
    let host = host(3);
    for _ in 0..3 {
        host.call_command("boom", &[]).unwrap_err();
    }
    assert!(is_tripped(
        &host.call_command("boom", &[]),
        "命令 \"boom\""
    ));
    assert_eq!(host.call_plugin_fn("p", "hits", &[]).unwrap(), 3);
    // 同一个函数换个入口调用（不带归属）照常执行
    host.call_plugin_fn("p", "doBoom", &[]).unwrap_err();
    assert_eq!(host.call_plugin_fn("p", "hits", &[]).unwrap(), 4);
    assert_eq!(host.plugin_state("p"), Some(PluginState::Active));
}

#[test]
fn hooks_are_sites() {
    let host = host(3);
    for _ in 0..3 {
        assert!(host.call_hook("ping", serde_json::json!({}))[0].result.is_err());
    }
    let outcomes = host.call_hook("ping", serde_json::json!({}));
    assert!(is_tripped(&outcomes[0].result, "hook 事件 \"ping\""));
    assert_eq!(host.call_plugin_fn("p", "hits", &[]).unwrap(), 3);
    assert_eq!(host.call_command("ok", &[]).unwrap(), 1);
}

/// 宿主可以用策略把某些归属改回按插件计。
struct WholePlugin;
impl BreakerPolicy for WholePlugin {
    fn isolate(&self, _: &str, _: &str) -> bool {
        false
    }
}

#[test]
fn policy_can_count_sites_against_the_plugin() {
    let host = host(3);
    host.set_breaker_policy(Arc::new(WholePlugin));
    for _ in 0..3 {
        host.call_command("boom", &[]).unwrap_err();
    }
    assert!(matches!(
        host.plugin_state("p"),
        Some(PluginState::Disabled { reason }) if reason.contains("熔断")
    ));
    assert!(host
        .drain_events()
        .iter()
        .any(|e| matches!(e, HostEvent::AutoDisabled { .. })));
}

/// 内存状态超限不是某个扩展点的问题，仍然按插件计。
#[test]
fn state_overflow_counts_against_the_plugin() {
    let host = PluginHost::new(
        SandboxPolicy {
            max_state_bytes: 2_000,
            ..SandboxPolicy::default()
        },
        BreakerConfig {
            max_errors: 3,
            window: Duration::from_secs(5),
        },
    );
    host.set_breaker_policy(Arc::new(WholePlugin));
    host.load_source(MANIFEST, SCRIPT).unwrap();
    for _ in 0..3 {
        let err = host
            .call_plugin_fn_at("p", PANEL, "grow", &[serde_json::json!(50)], None)
            .unwrap_err();
        assert!(matches!(err, PluginError::Limit { kind: "state", .. }), "{err}");
    }
    assert!(host.tripped_sites("p").is_empty());
    assert!(matches!(
        host.plugin_state("p"),
        Some(PluginState::Disabled { reason }) if reason.contains("熔断")
    ));
}

/// 冷却到期后下一次调用是探测：成功就清零，失败立即重新熔断，冷却翻倍。
#[test]
fn site_recovers_after_cooldown() {
    let host = host(3);
    host.set_breaker_policy(Arc::new(ExponentialRecovery::new(BASE)));
    for _ in 0..3 {
        panel(&host).unwrap_err();
    }
    assert!(is_tripped(&panel(&host), PANEL), "刚熔断，冷却没到");

    std::thread::sleep(Duration::from_millis(80));
    // 探测失败：不执行下一次就直接重新熔断，冷却翻倍成 100ms
    assert!(matches!(panel(&host), Err(PluginError::Runtime(_))));
    assert!(is_tripped(&panel(&host), PANEL));
    let tripped = host.tripped_sites("p");
    assert!(tripped[0].1.contains("探测"), "{}", tripped[0].1);
    std::thread::sleep(Duration::from_millis(80));
    assert!(
        is_tripped(&panel(&host), PANEL),
        "第二次熔断的冷却是 100ms，80ms 时还没到"
    );

    // 冷却到期，探测成功：这个界面的熔断簿记清零
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if host
            .call_plugin_fn_at("p", PANEL, "doOk", &[], None)
            .is_ok()
            || Instant::now() >= deadline
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(host.tripped_sites("p").is_empty());
    assert!(host
        .drain_events()
        .iter()
        .any(|e| matches!(e, HostEvent::SiteTripped { site, reason, .. }
                 if site == PANEL && reason.contains("探测"))));
}

#[test]
fn host_can_clear_tripped_sites() {
    let host = host(3);
    let other = "面板 \"other\"";
    for _ in 0..3 {
        panel(&host).unwrap_err();
        host.call_plugin_fn_at("p", other, "render", &[], None)
            .unwrap_err();
    }
    assert_eq!(host.tripped_sites("p").len(), 2);

    assert!(host.clear_tripped("p", Some(PANEL)));
    assert_eq!(host.tripped_sites("p")[0].0, other, "只清指定的那个");
    assert!(matches!(panel(&host), Err(PluginError::Runtime(_))), "清掉后照常执行");

    assert!(host.clear_tripped("p", None));
    assert!(host.tripped_sites("p").is_empty());
    assert_eq!(host.plugin_state("p"), Some(PluginState::Active));
    assert!(!host.clear_tripped("nope", None));
}
