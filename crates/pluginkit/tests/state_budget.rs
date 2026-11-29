//! 内存状态上限（`SandboxPolicy::max_state_bytes`）：脚本跨调用留在顶层
//! 变量里的内容有配额，超限的调用报错，插件的状态清空并重新初始化。

use std::time::Duration;

use pluginkit::{BreakerConfig, PluginError, PluginHost, PluginState, SandboxPolicy};

const MANIFEST: &str = "id = \"p\"\nname = \"p\"\npermissions = [\"commands\"]\n";

const SCRIPT: &str = r#"
let acc = "";
let chunk = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
let arr = [];
let m = #{};
let x = [];
fn plugin_init() { register_command("ping", "doPing"); }
fn doPing() { "pong"; }
fn accLen() { acc.len(); }
fn grow(n) { for i in 0..n { acc += chunk; } }
fn push(n) { for i in 0..n { arr += [i]; } }
fn put(n) { for i in 0..n { m["key" + i] = "valuevalue"; } }
fn nest(n) { for i in 0..n { x = [x]; } }
"#;

const BUDGET: usize = 2_000;

fn host(max_state_bytes: usize, max_errors: usize) -> PluginHost {
    let host = PluginHost::new(
        SandboxPolicy {
            max_state_bytes,
            ..SandboxPolicy::default()
        },
        BreakerConfig {
            max_errors,
            window: Duration::from_secs(60),
        },
    );
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host
}

fn grow(host: &PluginHost, n: i64) -> Result<serde_json::Value, PluginError> {
    host.call_plugin_fn("p", "grow", &[serde_json::json!(n)])
}

/// 每次 `grow` 的实参。
fn arg(n: i64) -> Vec<serde_json::Value> {
    vec![serde_json::json!(n)]
}

#[test]
fn default_budget_is_one_megabyte() {
    assert_eq!(SandboxPolicy::default().max_state_bytes, 1024 * 1024);
}

/// 每次调用只追加 100 字节，单个值的限额管不到；累积超过上限后这次
/// 调用报 Limit，状态清空，扩展点重新登记，插件继续可用。
#[test]
fn growth_across_calls_is_capped_and_then_reset() {
    let host = host(BUDGET, 5);
    let mut calls = 0;
    let err = loop {
        calls += 1;
        break match grow(&host, 1) {
            Err(e) => e,
            Ok(_) if calls >= 60 => panic!("追加 60 次还没超 {BUDGET} 字节的上限"),
            Ok(_) => continue,
        };
    };
    assert!(
        (10..40).contains(&calls),
        "2KB 的上限应在十几次调用后用完，实际 {calls}"
    );
    assert!(
        matches!(&err, PluginError::Limit { kind: "state", detail }
                 if detail.contains("max_state_bytes")),
        "{err}"
    );

    // 状态回到刚装载的样子，扩展点还在
    assert_eq!(host.call_plugin_fn("p", "accLen", &[]).unwrap(), 0);
    assert_eq!(host.call_command("ping", &[]).unwrap(), "pong");
    grow(&host, 1).unwrap();
    assert_eq!(host.call_plugin_fn("p", "accLen", &[]).unwrap(), 100);
}

/// 数组、map 和嵌套都按内容计入。
#[test]
fn containers_count_toward_the_budget() {
    let host = host(BUDGET, 5);
    let call = |f: &str, n: i64| host.call_plugin_fn("p", f, &arg(n));
    call("push", 50).unwrap();
    call("put", 10).unwrap();
    call("nest", 30).unwrap();
    let over = |f: &str, n: i64| {
        let err = call(f, n).unwrap_err();
        assert!(
            matches!(&err, PluginError::Limit { kind: "state", .. }),
            "{f} 应报内存状态超限，实际 {err}"
        );
    };
    over("push", 100);
    over("put", 100);
    // 每层只有一个元素，总量很小，但嵌套深度过线同样按超限处理
    over("nest", 150);
}

#[test]
fn zero_disables_the_budget() {
    let host = host(0, 5);
    for _ in 0..60 {
        grow(&host, 100).unwrap();
    }
    // 60 万字节：换成别的测试用的 2KB 上限，第一个调用就超了。上限为 0
    // 时不受约束
    assert_eq!(host.call_plugin_fn("p", "accLen", &[]).unwrap(), 60 * 100 * 100);
}

/// 初始化就撑爆状态的插件不上架。
#[test]
fn init_over_budget_fails_the_load() {
    let host = PluginHost::new(
        SandboxPolicy {
            max_state_bytes: BUDGET,
            ..SandboxPolicy::default()
        },
        BreakerConfig::default(),
    );
    // 直接内联追加的循环：从 plugin_init 里再调别的函数时，那个函数看不到
    // 顶层变量（Rhai 的作用域规则），所以不能写成 grow(50)
    let script = SCRIPT.replace(
        "fn plugin_init() { register_command(\"ping\", \"doPing\"); }",
        "fn plugin_init() { register_command(\"ping\", \"doPing\"); \
         for i in 0..50 { acc += chunk; } }",
    );
    let err = host.load_source(MANIFEST, &script).unwrap_err().to_string();
    assert!(err.contains("plugin_init 失败"), "{err}");
    assert!(err.contains("max_state_bytes"), "{err}");
}

/// 反复超限是运行错误，计入熔断。
#[test]
fn repeated_overflows_trip_the_breaker() {
    let host = host(BUDGET, 3);
    for _ in 0..3 {
        let err = grow(&host, 100).unwrap_err();
        assert!(matches!(err, PluginError::Limit { kind: "state", .. }), "{err}");
    }
    assert!(
        matches!(host.plugin_state("p"), Some(PluginState::Disabled { .. })),
        "三次超限后应熔断"
    );
}
