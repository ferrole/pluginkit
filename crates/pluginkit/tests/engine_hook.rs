//! 宿主引擎钩子：宿主经 `add_engine_hook` 注册原生函数——按插件权限门控、
//! 原生报错计入熔断、在 pluginkit 自身 API 之后运行、加载后登记不追溯。

use std::sync::Arc;
use std::time::Duration;

use pluginkit::{BreakerConfig, EngineCtx, PluginHost, PluginState, SandboxPolicy};
use rhai::{Dynamic, EvalAltResult, INT};
use serde_json::json;

fn manifest(id: &str, permissions: &str) -> String {
    format!("id = \"{id}\"\nname = \"{id}\"\npermissions = [{permissions}]\n")
}

#[test]
fn native_fns_register_per_plugin_and_gate_by_permission() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.add_engine_hook(Arc::new(
        |engine: &mut rhai::Engine, ctx: &EngineCtx<'_>| {
            // 与 pluginkit 同一哲学：没申请 math 权限的插件，函数根本不存在
            if ctx.permissions.contains("math") {
                engine.register_fn("host_add", |a: INT, b: INT| a + b);
            }
            // 注册期拿到调用者身份，按插件固化进闭包——运行时不必再查
            let plugin_id = ctx.plugin_id.to_string();
            engine.register_fn("whoami", move || plugin_id.clone());
        },
    ));
    let script = r#"
fn sum(a, b) { host_add(a, b) }
fn me() { whoami() }
"#;
    h.load_source(&manifest("granted", "\"math\""), script)
        .unwrap();
    h.load_source(&manifest("denied", ""), script).unwrap();

    assert_eq!(
        h.call_plugin_fn("granted", "sum", &[json!(2), json!(3)])
            .unwrap(),
        json!(5)
    );
    let err = h
        .call_plugin_fn("denied", "sum", &[json!(2), json!(3)])
        .unwrap_err();
    assert!(err.to_string().contains("host_add"), "{err}");
    assert_eq!(
        h.call_plugin_fn("granted", "me", &[]).unwrap(),
        json!("granted")
    );
    assert_eq!(
        h.call_plugin_fn("denied", "me", &[]).unwrap(),
        json!("denied")
    );
}

#[test]
fn native_fn_errors_are_plugin_runtime_errors() {
    let h = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 2,
            window: Duration::from_secs(60),
        },
    );
    h.add_engine_hook(Arc::new(|engine: &mut rhai::Engine, _: &EngineCtx<'_>| {
        engine.register_fn(
            "host_query",
            |key: &str| -> Result<Dynamic, Box<EvalAltResult>> {
                Err(pluginkit::script_err(format!("宿主侧失败: {key}")))
            },
        );
    }));
    h.load_source(&manifest("demo", ""), r#"fn q(key) { host_query(key); }"#)
        .unwrap();

    // 宿主函数的报错原样回到脚本侧，并计入该插件的熔断
    let err = h.call_plugin_fn("demo", "q", &[json!("db")]).unwrap_err();
    assert!(err.to_string().contains("宿主侧失败: db"), "{err}");
    assert!(matches!(h.plugin_state("demo"), Some(PluginState::Active)));
    let _ = h.call_plugin_fn("demo", "q", &[json!("db")]).unwrap_err();
    assert!(matches!(
        h.plugin_state("demo"),
        Some(PluginState::Disabled { .. })
    ));
}

#[test]
fn hooks_run_after_pluginkit_api() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.add_engine_hook(Arc::new(|engine: &mut rhai::Engine, _: &EngineCtx<'_>| {
        // 同名同参数个数的注册覆盖 pluginkit 版本——这里只为钉住顺序
        engine.register_fn("now_ms", || 7 as INT);
    }));
    h.load_source(&manifest("demo", ""), "fn t() { now_ms(); }")
        .unwrap();
    assert_eq!(h.call_plugin_fn("demo", "t", &[]).unwrap(), json!(7));
}

#[test]
fn hooks_registered_after_load_do_not_retrofit() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let script = "fn q() { late(); }";
    h.load_source(&manifest("demo", ""), script).unwrap();
    h.add_engine_hook(Arc::new(|engine: &mut rhai::Engine, _: &EngineCtx<'_>| {
        engine.register_fn("late", || 1 as INT);
    }));
    // 钩子在引擎构建期跑：已加载的插件不会补注册
    assert!(h.call_plugin_fn("demo", "q", &[]).is_err());
    h.reload_script("demo", script).unwrap();
    assert_eq!(h.call_plugin_fn("demo", "q", &[]).unwrap(), json!(1));
}

rhai::def_package! {
    /// 测试用外部 Rhai Package
    DemoPackage(module) {
        module.set_native_fn("pkg_double", |x: INT| Ok(x * 2));
    }
}

#[test]
fn add_package_registers_for_all_plugins() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.add_package(DemoPackage::new());
    h.load_source(&manifest("a", ""), "fn run(x) { pkg_double(x) }")
        .unwrap();
    assert_eq!(
        h.call_plugin_fn("a", "run", &[json!(21)]).unwrap(),
        json!(42)
    );
}

#[test]
fn add_package_gated_respects_permission() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.add_package_gated("extra", DemoPackage::new());
    let script = "fn run(x) { pkg_double(x) }";
    h.load_source(&manifest("ok", "\"extra\""), script).unwrap();
    h.load_source(&manifest("no", ""), script).unwrap();

    assert_eq!(
        h.call_plugin_fn("ok", "run", &[json!(5)]).unwrap(),
        json!(10)
    );
    let err = h.call_plugin_fn("no", "run", &[json!(5)]).unwrap_err();
    assert!(err.to_string().contains("pkg_double"), "{err}");
}
