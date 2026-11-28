//! M1 沙箱护栏端到端：恶意/失控脚本必须被限额拦住，宿主与 UI 不受影响。

use std::time::{Duration, Instant};

use pluginkit::{BreakerConfig, PluginError, PluginHost, SandboxPolicy};

fn manifest_with(perms: &[&str]) -> String {
    format!(
        r#"id = "sandbox"
name = "Sandbox"
version = "0.1.0"
api_version = 1
permissions = [{}]
"#,
        perms
            .iter()
            .map(|p| format!("{p:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

/// 收紧的沙箱：操作数 10 万、字符串 1KB、调用超时 100ms。
fn tight_policy() -> SandboxPolicy {
    SandboxPolicy {
        max_operations: 100_000,
        max_string_size: 1_000,
        max_array_size: 1_000,
        max_call_levels: 16,
        call_timeout: Some(Duration::from_millis(100)),
        ..SandboxPolicy::default()
    }
}

fn host() -> PluginHost {
    PluginHost::new(tight_policy(), BreakerConfig::default())
}

#[test]
fn infinite_loop_hits_operations_limit() {
    let h = host();
    let script = r#"
fn plugin_init() { register_command("spin", "do_spin"); }
fn do_spin() { let x = 0; loop { x += 1; } }
"#;
    h.load_source(&manifest_with(&["commands"]), script)
        .unwrap();
    let start = Instant::now();
    let err = h.call_command("spin", &[]).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(
            err,
            PluginError::Limit {
                kind: "operations",
                ..
            }
        ),
        "实际: {err:?}"
    );
    // 不能烧超过 2 秒（时间片 + 操作数双保险下应毫秒级完成）
    assert!(
        elapsed < Duration::from_secs(2),
        "死循环拦太慢: {elapsed:?}"
    );
}

#[test]
fn memory_bomb_hits_string_limit() {
    let h = host();
    let script = r#"
fn plugin_init() { register_command("bomb", "do_bomb"); }
fn do_bomb() { let s = ""; for i in 0..100000 { s += "aaaaaaaaaaaaaaaaaaaa"; } s; }
"#;
    h.load_source(&manifest_with(&["commands"]), script)
        .unwrap();
    let err = h.call_command("bomb", &[]).unwrap_err();
    assert!(
        matches!(err, PluginError::Limit { .. }),
        "字符串膨胀应被限额拦住，实际: {err:?}"
    );
}

#[test]
fn busy_loop_hits_wall_clock_timeout() {
    // 单测墙钟片：操作数放开（避免先撞操作数限额），只靠时间片兜底
    let policy = SandboxPolicy {
        max_operations: u64::MAX,
        call_timeout: Some(Duration::from_millis(100)),
        ..tight_policy()
    };
    let h = PluginHost::new(policy, BreakerConfig::default());
    let script = r#"
fn plugin_init() { register_command("busy", "do_busy"); }
fn do_busy() { let x = 0; while true { x += 1; } }
"#;
    h.load_source(&manifest_with(&["commands"]), script)
        .unwrap();
    let start = Instant::now();
    let err = h.call_command("busy", &[]).unwrap_err();
    let elapsed = start.elapsed();
    assert!(
        matches!(err, PluginError::Timeout { ms: 100 }),
        "实际: {err:?}"
    );
    // 超时后立刻返回，最多容忍 2s
    assert!(
        elapsed < Duration::from_secs(2),
        "超时中止太慢: {elapsed:?}"
    );
}

#[test]
fn deep_recursion_hits_call_levels() {
    let h = host();
    let script = r#"
fn plugin_init() { register_command("rec", "do_rec"); }
fn rec(n) { rec(n + 1); }
fn do_rec() { rec(0); }
"#;
    h.load_source(&manifest_with(&["commands"]), script)
        .unwrap();
    let err = h.call_command("rec", &[]).unwrap_err();
    assert!(matches!(err, PluginError::Limit { .. }), "实际: {err:?}");
}

#[test]
fn eval_is_disabled() {
    let h = host();
    let script = r#"
fn plugin_init() { register_command("ev", "do_ev"); }
fn do_ev() { eval("1 + 1"); }
"#;
    let err = h
        .load_source(&manifest_with(&["commands"]), script)
        .expect_err("eval 被禁用应编译失败");
    assert!(matches!(err, PluginError::Compile(_)), "实际: {err:?}");
}

#[test]
fn module_import_is_blocked() {
    let h = host();
    let script = r#"
fn plugin_init() { register_command("imp", "do_imp"); }
fn do_imp() { import "evil" as e; e::steal(); }
"#;
    h.load_source(&manifest_with(&["commands"]), script)
        .unwrap();
    let err = h.call_command("imp", &[]).unwrap_err();
    assert!(
        matches!(err, PluginError::Runtime(_) | PluginError::FnMissing(_)),
        "import 应被 DummyModuleResolver 拦住，实际: {err:?}"
    );
}

#[test]
fn deeply_nested_expression_hits_parse_depth() {
    // 解析深度限制仍生效：32 层括号嵌套在编译期被拒
    let h = host();
    let mut expr = String::new();
    for _ in 0..100 {
        expr.push('(');
    }
    expr.push('1');
    for _ in 0..100 {
        expr.push(')');
    }
    let script = format!(
        r#"
fn plugin_init() {{ register_command("deep", "do_deep"); }}
fn do_deep() {{ let x = {expr}; x }}
"#
    );
    let err = h
        .load_source(&manifest_with(&["commands"]), &script)
        .expect_err("超深表达式应编译失败");
    assert!(matches!(err, PluginError::Compile(_)), "实际: {err:?}");
}

#[test]
fn normal_script_runs_fine_under_tight_sandbox() {
    // 护栏不误伤正常脚本
    let h = host();
    let script = r#"
const LIMIT = 100;
fn plugin_init() { register_command("sum", "do_sum"); }
fn do_sum(n) { let t = 0; for i in 0..n { if i >= LIMIT { break; } t += i; } t; }
"#;
    h.load_source(&manifest_with(&["commands"]), script)
        .unwrap();
    let v = h.call_command("sum", &[serde_json::json!(1000)]).unwrap();
    assert_eq!(v, serde_json::json!(4950));
}
