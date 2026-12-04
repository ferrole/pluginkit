use super::*;
use crate::policy::{BreakerConfig, SandboxPolicy};

fn host() -> PluginHost {
    PluginHost::new(SandboxPolicy::default(), BreakerConfig::default())
}

const MANIFEST: &str = r#"
id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["commands", "hooks", "storage"]
"#;

const CONFIG_MANIFEST: &str = r#"
id = "cfg-demo"
name = "CfgDemo"
version = "0.1.0"
api_version = 1
permissions = ["config", "hooks", "storage"]

[[config]]
key = "columns"
type = "int"
default = 6
min = 1
max = 12

[[config]]
key = "mode"
type = "enum"
default = "fill"
options = ["fill", "fit"]

[[config]]
key = "title"
default = "demo"
"#;

#[test]
fn config_script_api_roundtrip() {
    let h = host();
    let script = r#"
fn cfg_columns() { config_get("columns") }
fn cfg_set_columns(n) { config_set("columns", n); }
fn cfg_mode() { config_get("mode") }
fn cfg_all() { config_all() }
fn cfg_reset() { config_reset() }
fn cfg_undeclared() { config_get("nope") }
"#;
    h.load_source(CONFIG_MANIFEST, script).unwrap();
    // 未写入 → 默认值
    let v = h.call_plugin_fn("cfg-demo", "cfg_columns", &[]).unwrap();
    assert_eq!(v, serde_json::json!(6));
    // 脚本写入
    h.call_plugin_fn("cfg-demo", "cfg_set_columns", &[serde_json::json!(9)])
        .unwrap();
    let v = h.call_plugin_fn("cfg-demo", "cfg_columns", &[]).unwrap();
    assert_eq!(v, serde_json::json!(9));
    // 越界被 schema 拦下
    let err = h
        .call_plugin_fn("cfg-demo", "cfg_set_columns", &[serde_json::json!(99)])
        .unwrap_err();
    assert!(err.to_string().contains("上界"), "{err}");
    // 宿主侧同一条校验路径
    assert!(
        h.config_set_value("cfg-demo", "columns", serde_json::json!(12))
            .is_ok()
    );
    assert!(
        h.config_set_value("cfg-demo", "columns", serde_json::json!(0))
            .is_err()
    );
    // config_all 未写入键回默认
    let v = h.call_plugin_fn("cfg-demo", "cfg_all", &[]).unwrap();
    assert_eq!(v["columns"], serde_json::json!(12));
    assert_eq!(v["mode"], serde_json::json!("fill"));
    // reset 后回默认
    h.call_plugin_fn("cfg-demo", "cfg_reset", &[]).unwrap();
    let v = h.call_plugin_fn("cfg-demo", "cfg_columns", &[]).unwrap();
    assert_eq!(v, serde_json::json!(6));
    // 未声明键报错并给出声明清单
    let err = h
        .call_plugin_fn("cfg-demo", "cfg_undeclared", &[])
        .unwrap_err();
    assert!(err.to_string().contains("未在 manifest"), "{err}");
}

#[test]
fn config_changed_hook_reaches_plugin() {
    let h = host();
    h.add_known_hook_events(&["config_changed"]);
    let script = r#"
fn plugin_init() { register_hook("config_changed", "on_config_changed"); }
fn on_config_changed(payload) { storage_set("last", payload.key); }
fn peek() { storage_get("last") }
"#;
    h.load_source(CONFIG_MANIFEST, script).unwrap();
    h.config_set_value("cfg-demo", "mode", serde_json::json!("fit"))
        .unwrap();
    // config_changed 是定向事件：只投给配置被改动的那个插件
    let outcomes = h.call_hook_to(
        "cfg-demo",
        "config_changed",
        serde_json::json!({"key": "mode", "value": "fit"}),
    );
    assert_eq!(outcomes.len(), 1);
    let v = h.call_plugin_fn("cfg-demo", "peek", &[]).unwrap();
    assert_eq!(v, serde_json::json!("mode"));
}

#[test]
fn load_command_and_call() {
    let h = host();
    // rhai 语义：脚本函数看不到顶层 let（只有 const 全局），可变状态走 storage。
    let script = r#"
fn plugin_init() {
    storage_set("total", 0);
    register_command("inc", "do_inc");
}
fn do_inc(by) {
    let t = storage_get("total");
    t += by;
    storage_set("total", t);
    log_info("inc");
    t;
}
"#;
    let id = h.load_source(MANIFEST, script).unwrap();
    assert_eq!(id, "demo");

    let v = h.call_command("inc", &[serde_json::json!(2)]).unwrap();
    assert_eq!(v, serde_json::json!(2));
    let v = h.call_command("inc", &[serde_json::json!(3)]).unwrap();
    assert_eq!(v, serde_json::json!(5)); // storage 状态跨调用保持

    let logs = h.drain_logs();
    assert!(logs.iter().any(|l| l.message == "inc"));
}

#[test]
fn unload_removes_registrations() {
    let h = host();
    let script = r#"
fn plugin_init() { register_command("go", "on_go"); }
fn on_go() { 1; }
"#;
    h.load_source(MANIFEST, script).unwrap();
    assert!(h.registry_snapshot().command("go").is_some());
    h.unload("demo").unwrap();
    assert!(h.registry_snapshot().command("go").is_none());
    assert!(h.plugin_state("demo").is_none());
}

#[test]
fn storage_roundtrip() {
    let h = host();
    let script = r#"
fn plugin_init() { register_command("save", "do_save"); register_command("load", "do_load"); }
fn do_save(v) { storage_set("last", v); }
fn do_load() { storage_get("last"); }
"#;
    h.load_source(MANIFEST, script).unwrap();
    h.call_command("save", &[serde_json::json!({"path": "/a"} )])
        .unwrap();
    let v = h.call_command("load", &[]).unwrap();
    assert_eq!(v, serde_json::json!({"path": "/a"}));
}

#[test]
fn async_task_roundtrip_to_on_task_done() {
    struct SlowDouble;
    impl crate::tasks::TaskRunner for SlowDouble {
        fn run(
            &self,
            kind: &str,
            payload: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            assert_eq!(kind, "slow-double");
            std::thread::sleep(std::time::Duration::from_millis(40));
            Ok(serde_json::json!({ "n": payload["n"].as_i64().unwrap_or(0) * 2 }))
        }
        fn supports(&self, kind: &str) -> bool {
            kind == "slow-double"
        }
    }
    struct AlwaysErr;
    impl crate::tasks::TaskRunner for AlwaysErr {
        fn run(
            &self,
            _k: &str,
            _p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            Err("网络炸了".into())
        }
    }

    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#;
    let script = r#"
fn plugin_init() {
    register_command("fetch", "do_fetch");
    register_command("fetch-bad", "do_fetch_bad");
}
fn do_fetch(n) { task_run("slow-double", #{ n: n }); }
fn do_fetch_bad() { task_run("slow-double", #{ n: -1 }); }
fn on_task_done(res) {
    if res.ok { storage_set("last", res.value); }
    else { storage_set("last_error", res.error); }
}
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    h.set_task_runner(std::sync::Arc::new(SlowDouble));
    h.call_command("fetch", &[serde_json::json!(21)]).unwrap();
    // 任务在后台跑，poll 立即无结果；等完成后回投
    assert!(h.poll_tasks().is_empty());
    std::thread::sleep(std::time::Duration::from_millis(120));
    let outcomes = h.poll_tasks();
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].ok);
    let got = h.storage_snapshot()[&("demo".into(), "last".into())].clone();
    assert_eq!(got, serde_json::json!({ "n": 42 }));

    // 失败路径：ok:false + error 文本
    h.set_task_runner(std::sync::Arc::new(AlwaysErr));
    h.call_command("fetch-bad", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(120));
    assert_eq!(h.poll_tasks().len(), 1);
    assert_eq!(
        h.storage_snapshot()[&("demo".into(), "last_error".into())],
        serde_json::json!("网络炸了")
    );
}

#[test]
fn task_progress_reaches_on_task_progress_before_done() {
    struct Prog;
    impl crate::tasks::TaskRunner for Prog {
        fn run(
            &self,
            _k: &str,
            _p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            Ok(serde_json::json!({}))
        }
        fn run_with_progress(
            &self,
            _k: &str,
            _p: &serde_json::Value,
            progress: &dyn Fn(f64, String),
        ) -> Result<serde_json::Value, serde_json::Value> {
            progress(0.25, "四分之一".into());
            Ok(serde_json::json!({}))
        }
    }
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#;
    let script = r#"
fn plugin_init() {
    register_command("fetch", "do_fetch");
    register_command("peek", "do_peek");
}
fn do_fetch() { task_run("p", #{}, "dl"); }
fn do_peek(k) { storage_get(k); }
fn on_task_progress(res) {
    storage_set("frac", res.frac);
    storage_set("msg", res.msg);
    storage_set("tag", res.tag);
}
fn on_task_done(res) { storage_set("done", true); }
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    h.set_task_runner(std::sync::Arc::new(Prog));
    h.call_command("fetch", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    assert_eq!(h.poll_tasks().len(), 1);
    // 进度先于完成回投（同一 poll 内），两个回调都到了
    let snap = h.storage_snapshot();
    assert_eq!(
        snap[&("demo".into(), "frac".into())],
        serde_json::json!(0.25)
    );
    assert_eq!(
        snap[&("demo".into(), "msg".into())],
        serde_json::json!("四分之一")
    );
    assert_eq!(
        snap[&("demo".into(), "tag".into())],
        serde_json::json!("dl")
    );
    assert_eq!(
        snap[&("demo".into(), "done".into())],
        serde_json::json!(true)
    );
}

#[test]
fn task_progress_silently_dropped_without_hook() {
    struct Prog;
    impl crate::tasks::TaskRunner for Prog {
        fn run(
            &self,
            _k: &str,
            _p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            Ok(serde_json::json!({}))
        }
        fn run_with_progress(
            &self,
            _k: &str,
            _p: &serde_json::Value,
            progress: &dyn Fn(f64, String),
        ) -> Result<serde_json::Value, serde_json::Value> {
            progress(0.5, "half".into());
            Ok(serde_json::json!({}))
        }
    }
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "commands"]
"#;
    // 没有 on_task_progress：进度静默丢弃（高频通道不告警，与
    // on_task_done 缺失的警告策略刻意不同）
    let h = host();
    h.load_source(
        manifest,
        r#"fn plugin_init() { register_command("go", "do_go"); }
               fn do_go() { task_run("p", #{}); }
               fn on_task_done(res) { res; }"#,
    )
    .unwrap();
    h.set_task_runner(std::sync::Arc::new(Prog));
    h.call_command("go", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    h.poll_tasks();
    assert!(
        !h.drain_logs()
            .iter()
            .any(|l| l.message.contains("on_task_progress"))
    );
}

#[test]
fn restore_storage_before_load() {
    let h = host();
    let mut map = std::collections::HashMap::new();
    map.insert(
        ("demo".to_string(), "total".to_string()),
        serde_json::json!(99),
    );
    h.restore_storage(map);
    h.load_source(
        MANIFEST,
        r#"fn plugin_init() { register_command("load", "do_load"); }
               fn do_load() { storage_get("total"); }"#,
    )
    .unwrap();
    assert_eq!(h.call_command("load", &[]).unwrap(), serde_json::json!(99));
}

#[test]
fn call_plugin_fn_for_bridges() {
    let h = host();
    h.load_source(
        r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["panel"]
"#,
        r#"fn plugin_init() { register_panel("p1", "render", "right"); }
               fn render() { #{ type: "text", text: "hi" }; }
               fn other() { 1; }"#,
    )
    .unwrap();
    let tree = h
        .call_plugin_fn("demo", "render", &[])
        .expect("渲染函数应可直调");
    assert_eq!(tree["type"], "text");
    // 缺失函数 → 明确错误
    assert!(matches!(
        h.call_plugin_fn("demo", "nope", &[]),
        Err(PluginError::FnMissing(_))
    ));
    // 未加载插件 → NotLoaded
    assert!(matches!(
        h.call_plugin_fn("ghost", "render", &[]),
        Err(PluginError::NotLoaded(_))
    ));
}

#[test]
fn hooks_dispatch_and_errors_isolated() {
    let h = host();
    h.load_source(
        MANIFEST,
        r#"fn plugin_init() { register_hook("startup", "on_start"); }
               fn on_start(data) { data["x"] + 1; }"#,
    )
    .unwrap();
    h.load_source(
        r#"id = "bad"
name = "Bad"
version = "0.1.0"
api_version = 1
permissions = ["hooks"]
"#,
        r#"fn plugin_init() { register_hook("startup", "on_start"); }
               fn on_start(data) { throw "boom"; }"#,
    )
    .unwrap();
    let outs = h.call_hook("startup", serde_json::json!({"x": 41}));
    assert_eq!(outs.len(), 2);
    let good = outs.iter().find(|o| o.plugin_id == "demo").unwrap();
    assert_eq!(good.result.as_ref().unwrap(), &serde_json::json!(42));
    let bad = outs.iter().find(|o| o.plugin_id == "bad").unwrap();
    assert!(bad.result.is_err());
}

#[test]
fn circuit_breaker_disables_plugin() {
    let h = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 3,
            window: std::time::Duration::from_secs(60),
        },
    );
    let script = r#"
fn plugin_init() { register_command("boom", "do_boom"); }
fn do_boom() { throw "always fails"; }
"#;
    h.load_source(MANIFEST, script).unwrap();
    for _ in 0..3 {
        assert!(h.call_plugin_fn("demo", "do_boom", &[]).is_err());
    }
    match h.plugin_state("demo") {
        Some(PluginState::Disabled { reason }) => assert!(reason.contains("熔断")),
        other => panic!("期望已熔断禁用，实际 {other:?}"),
    }
    // 熔断后命令已摘除
    assert!(h.registry_snapshot().command("boom").is_none());
    assert!(
        h.drain_events()
            .iter()
            .any(|e| matches!(e, HostEvent::AutoDisabled { .. }))
    );
}

#[test]
fn disable_then_enable_reregisters() {
    let h = host();
    let script = r#"fn plugin_init() { register_command("go", "on_go"); } fn on_go() { 7; }"#;
    h.load_source(MANIFEST, script).unwrap();
    h.disable("demo", "手动").unwrap();
    assert!(h.registry_snapshot().command("go").is_none());
    h.enable("demo").unwrap();
    assert_eq!(h.call_command("go", &[]).unwrap(), serde_json::json!(7));
}

#[test]
fn hot_reload_deep_tree_script_succeeds() {
    // 回归：描述树字面量较深，热重载预检引擎必须与正式引擎同限额，
    // 否则同一脚本"初载通过、重载被拒"。
    let h = host();
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["panel"]
"#;
    let script = r#"
fn plugin_init() { register_panel("p", "render", "right"); }
fn render() {
    #{
        type: "vstack", gap: 8,
        children: [
            #{ type: "hstack", gap: 8, children: [
                #{ type: "button", id: "a", label: "A", kind: "primary" },
                #{ type: "button", id: "b", label: "B", kind: "danger" },
                #{ type: "select", id: "s", options: ["甲", "乙", "丙"], selected: "甲" },
            ]},
            #{ type: "input", id: "in", value: "", placeholder: "p" },
            #{ type: "slider", id: "sl", value: 30, min: 0, max: 100 },
            #{ type: "list", children: [
                #{ type: "text", text: "1" }, #{ type: "text", text: "2" },
                #{ type: "text", text: "3" }, #{ type: "text", text: "4" },
            ]},
        ],
    };
}
"#;
    h.load_source(manifest, script).expect("初载应通过");
    h.reload_script("demo", script).expect("同脚本热重载应通过");
}

#[test]
fn hot_reload_bad_script_keeps_old_plugin() {
    let h = host();
    h.load_source(
        MANIFEST,
        r#"fn plugin_init() { register_command("v", "get_v"); } fn get_v() { 1; }"#,
    )
    .unwrap();
    let err = h
        .reload_script("demo", "fn broken { !!! }")
        .expect_err("坏脚本应编译失败");
    assert!(matches!(err, PluginError::Compile(_)));
    // 旧插件完好
    assert_eq!(h.call_command("v", &[]).unwrap(), serde_json::json!(1));
    // 好脚本热替换成功
    h.reload_script(
        "demo",
        r#"fn plugin_init() { register_command("v", "get_v"); } fn get_v() { 2; }"#,
    )
    .unwrap();
    assert_eq!(h.call_command("v", &[]).unwrap(), serde_json::json!(2));
}

/// 命令名被别的插件占用：后加载的插件照样上架，命令名改成
/// `<name>@<插件 id>`，`register_command` 把最终名字返回给脚本。
#[test]
fn command_name_taken_by_another_plugin_is_qualified() {
    let h = host();
    h.load_source(
        MANIFEST,
        r#"fn plugin_init() { register_command("same", "f1"); } fn f1() { 1; }"#,
    )
    .unwrap();
    h.load_source(
        r#"id = "other"
name = "Other"
version = "0.1.0"
api_version = 1
permissions = ["commands"]
"#,
        r#"
const NAME = register_command("same", "f2");
fn plugin_init() { register_command("name", "my_name"); }
fn f2() { 2; }
fn my_name() { NAME; }
"#,
    )
    .unwrap();
    assert_eq!(h.call_command("same", &[]).unwrap(), serde_json::json!(1));
    assert_eq!(
        h.call_command("same@other", &[]).unwrap(),
        serde_json::json!(2)
    );
    assert_eq!(
        h.call_command("name", &[]).unwrap(),
        serde_json::json!("same@other")
    );
    assert!(h.take_logs().iter().any(|log| log.level == LogLevel::Warn
        && log.plugin_id == "other"
        && log.message.contains("same@other")));
}

/// 同一插件重复登记同一个 id 仍是脚本错误：初始化失败，插件不上架。
#[test]
fn duplicate_command_within_one_plugin_fails_load() {
    let h = host();
    let err = h
        .load_source(
            MANIFEST,
            r#"fn plugin_init() { register_command("same", "f1"); register_command("same", "f1"); }
               fn f1() { 1; }"#,
        )
        .expect_err("同一插件重复登记应加载失败");
    assert!(err.to_string().contains("已被注册"), "{err}");
    assert!(h.plugin_ids().is_empty());
}

/// 面板、modal 同理；脚本用 `register_modal` 的返回值打开自己的 modal。
#[test]
fn panel_and_modal_ids_taken_by_another_plugin_are_qualified() {
    let h = host();
    h.load_source(
        r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["panel", "modal"]
"#,
        r#"fn plugin_init() {
    register_panel("main", "render", "right");
    register_modal("settings", "设置", "open_settings");
}
fn render() { #{ type: "text", text: "hi" }; }
fn open_settings() { #{ type: "text", text: "hi" }; }"#,
    )
    .unwrap();
    h.load_source(
        r#"id = "other"
name = "Other"
version = "0.1.0"
api_version = 1
permissions = ["panel", "modal", "commands"]
"#,
        r#"
const MODAL = register_modal("settings", "设置", "open_settings");
fn plugin_init() {
    register_panel("main", "render", "right");
    register_command("modal_name", "my_modal");
}
fn render() { #{ type: "text", text: "hi" }; }
fn open_settings() { #{ type: "text", text: "hi" }; }
fn my_modal() { MODAL; }
"#,
    )
    .expect("撞名的插件应照样加载");
    assert_eq!(h.panels().len(), 2);
    assert_eq!(h.panels()[1].id, "main@other");
    assert_eq!(h.modal_of("settings").unwrap().plugin_id, "demo");
    assert_eq!(h.modal_of("settings@other").unwrap().plugin_id, "other");
    assert_eq!(
        h.call_command("modal_name", &[]).unwrap(),
        serde_json::json!("settings@other")
    );
}

#[test]
fn host_specific_extension_points_are_gone_from_the_builtin_api() {
    let h = host();
    // 游戏界面 chrome、库视图是宿主专属的扩展点：核心不再内置对应的权限和
    // register_* 函数，插件申请了也只得到「未知权限」告警
    let err = h
        .load_source(
            r#"id = "demo"
name = "Demo"
permissions = ["chrome", "library"]
"#,
            r#"fn plugin_init() { register_game_chrome("shell", "render"); }
               fn render() { #{}; }"#,
        )
        .expect_err("register_game_chrome 已不是内置函数");
    assert!(err.to_string().contains("plugin_init"), "{err}");
    assert!(!h.permission_known("chrome"));
    assert!(!h.permission_known("library"));

    // 宿主自己登记后，同样的扩展点走通用路径：一个权限、一个扩展点种类
    h.register_extension_kind_with(crate::registry::ExtensionKind {
        name: "game_chrome".into(),
        permissions: vec!["chrome".into()],
        opts_schema: None,
        description: "游戏运行页的界面层".into(),
    })
    .unwrap();
    assert!(h.permission_known("chrome"));
    h.load_source(
        r#"id = "demo"
name = "Demo"
permissions = ["chrome"]
"#,
        r#"fn plugin_init() { register_extension("game_chrome", "shell", "render", #{}); }
           fn render(ctx) { #{ type: "text", text: ctx.name }; }"#,
    )
    .unwrap();
    let entries = h.extensions_of("game_chrome");
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].fn_name, "render");
    let tree = h
        .call_plugin_fn("demo", "render", &[serde_json::json!({ "name": "口袋绿" })])
        .unwrap();
    assert_eq!(tree["text"], "口袋绿");
}

/// 话多的插件占满日志环之后，安静插件的日志留得住；只有一个插件在写时
/// 淘汰的就是最早的一条。
#[test]
fn log_ring_evicts_from_the_chattiest_plugin_first() {
    let h = host();
    let cap = h.handles.log_cap;
    let manifest = |id: &str| format!("id = \"{id}\"\nname = \"{id}\"\n");
    h.load_source(&manifest("quiet"), "fn note(n) { log_info(n); }")
        .unwrap();
    h.load_source(
        &manifest("chatty"),
        "fn spam(n) { for i in 0..n { log_info(\"spam\" + i); } }",
    )
    .unwrap();
    h.clear_logs(); // 丢掉装载期的宿主日志
    h.call_plugin_fn("quiet", "note", &[serde_json::json!("早期")])
        .unwrap();
    // chatty 写满环再多写几条：被挤掉的全是它自己的
    h.call_plugin_fn("chatty", "spam", &[serde_json::json!(cap + 20)])
        .unwrap();
    let logs = h.drain_logs();
    assert!(logs.len() <= cap, "{}", logs.len());
    let kept = |id: &str| logs.iter().filter(|l| l.plugin_id == id).count();
    assert_eq!(kept("quiet"), 1, "quiet 的日志不该被挤掉");
    assert_eq!(kept("chatty"), cap - 1);
    // 安静的插件再写：环是满的，挤掉的还是 chatty 的
    h.call_plugin_fn("quiet", "note", &[serde_json::json!("晚期")])
        .unwrap();
    let logs = h.drain_logs();
    assert_eq!(logs.iter().filter(|l| l.plugin_id == "quiet").count(), 2);
    assert_eq!(
        logs.iter().filter(|l| l.plugin_id == "chatty").count(),
        cap - 2
    );
    assert!(
        logs.iter()
            .filter(|l| l.plugin_id == "chatty")
            .all(|l| l.message != "spam0")
    );

    // 只有一个插件在写：留的是最近的 cap 条
    h.clear_logs();
    h.call_plugin_fn("chatty", "spam", &[serde_json::json!(cap + 5)])
        .unwrap();
    let logs = h.drain_logs();
    assert_eq!(logs.len(), cap);
    assert_eq!(logs[0].message, "spam5");
    assert_eq!(logs[logs.len() - 1].message, format!("spam{}", cap + 4));
}

#[test]
fn registration_requires_a_defined_handler() {
    let h = host();
    // handler 写错名字：登记当场报错，plugin_init 失败，插件不上架；
    // 以前要等宿主路由到这个命令时才看到 Function not found
    let err = h
        .load_source(
            r#"id = "demo"
name = "Demo"
permissions = ["commands", "panel", "hooks"]
"#,
            r#"fn plugin_init() { register_command("go", "runn"); }
               fn run() { 1; }"#,
        )
        .expect_err("handler 不存在应加载失败");
    let msg = err.to_string();
    assert!(msg.contains("plugin_init"), "{msg}");
    assert!(
        msg.contains(r#"命令 的 handler 函数 "runn" 不存在"#),
        "{msg}"
    );

    // 顶层语句里的登记同样校验（函数表在跑顶层之前就填好了）
    let err = h
        .load_source(
            r#"id = "top"
name = "Top"
permissions = ["panel"]
"#,
            r#"const PANEL = register_panel("main", "render", "right");
               fn plugin_init() { (); }
               fn rendr() { #{}; }"#,
        )
        .expect_err("顶层登记的 handler 不存在应加载失败");
    assert!(err.to_string().contains(r#""render" 不存在"#), "{err}");

    // handler 存在就照常登记
    h.load_source(
        r#"id = "ok"
name = "Ok"
permissions = ["commands", "hooks"]
"#,
        r#"fn plugin_init() {
               register_command("go", "run");
               register_hook("startup", "run");
           }
           fn run() { 1; }"#,
    )
    .unwrap();
    assert_eq!(h.call_command("go", &[]).unwrap(), serde_json::json!(1));
    assert_eq!(
        h.hook_targets("startup"),
        [("ok".to_string(), "run".to_string())]
    );
}

#[test]
fn permission_gating_by_registration() {
    let h = host();
    // 无 storage 权限：storage_set 函数不存在 → plugin_init 失败 → 加载失败
    let err = h
        .load_source(
            r#"id = "nos"
name = "NoStorage"
version = "0.1.0"
api_version = 1
permissions = []
"#,
            r#"fn plugin_init() { storage_set("k", 1); }"#,
        )
        .expect_err("无权限调用应在加载期暴露");
    assert!(err.to_string().to_lowercase().contains("plugin_init"));
}

#[test]
fn load_dir_from_temp_dir() {
    let h = host();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plugin.toml"),
        r#"id = "filed"
name = "Filed"
version = "0.1.0"
api_version = 1
permissions = ["menu", "panel", "modal", "tray"]
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.rhai"),
        r#"
fn plugin_init() {
    register_menu("工具/你好", "on_menu");
    register_tray_item("插件/你好", "on_menu");
    register_panel("demo-panel", "render", "right");
    register_modal("demo-modal", "演示弹窗", "open_modal");
}
fn on_menu() { 1; }
fn render() { #{ type: "text", text: "hello" }; }
fn open_modal() { #{ text: "hi" }; }
"#,
    )
    .unwrap();
    let id = h.load_dir(dir.path()).unwrap();
    assert_eq!(id, "filed");
    let reg = h.registry_snapshot();
    assert_eq!(reg.menus().len(), 2);
    assert_eq!(reg.panels().len(), 1);
    assert_eq!(reg.modals().len(), 1);
    assert_eq!(reg.panels()[0].default_zone, "right");
    // 顶层时间戳合理
    assert!(crate::plugin::now_ms() > 1_700_000_000_000);
}

#[test]
fn storage_crud_and_namespacing() {
    let h = host();
    let script = r#"
fn plugin_init() {
    register_command("put", "do_put");
    register_command("keys", "do_keys");
    register_command("del", "do_del");
    register_command("clear", "do_clear");
    storage_set("a", 1);
}
fn do_put(k, v) { storage_set(k, v); }
fn do_keys() { storage_keys(); }
fn do_del(k) { storage_delete(k); }
fn do_clear() { storage_clear(); }
"#;
    let manifest = r#"id = "s1"
name = "S1"
version = "0.1.0"
api_version = 1
permissions = ["commands", "storage"]
"#;
    let other = r#"id = "s2"
name = "S2"
version = "0.1.0"
api_version = 1
permissions = ["commands", "storage"]
"#;
    h.load_source(manifest, script).unwrap();
    h.load_source(
        other,
        r#"fn plugin_init() { register_command("peek", "do_peek"); }
               fn do_peek(k) { storage_get(k); }"#,
    )
    .unwrap();

    // keys 只见自己的命名空间
    let keys = h.call_command("keys", &[]).unwrap();
    assert_eq!(keys, serde_json::json!(["a"]));
    // delete / 命名空间隔离
    h.call_command("put", &[serde_json::json!("b"), serde_json::json!("x")])
        .unwrap();
    assert_eq!(
        h.call_command("del", &[serde_json::json!("b")]).unwrap(),
        true
    );
    assert_eq!(
        h.call_command("del", &[serde_json::json!("b")]).unwrap(),
        false
    );
    assert!(
        h.call_command("peek", &[serde_json::json!("a")])
            .unwrap()
            .is_null()
    );
    // clear 只清自己的
    h.call_command("clear", &[]).unwrap();
    assert!(
        h.call_command("keys", &[])
            .unwrap()
            .as_array()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn storage_quota_enforced() {
    // 参数化跑两种后端：配额在 host_api 层按序列化大小算，与后端无关，
    // 语义必须逐字一致（防漂移）。
    let tmp = tempfile::tempdir().unwrap();
    for label in ["memory", "redb"] {
        let policy = SandboxPolicy {
            max_storage_keys: 1,
            max_storage_value_size: 64,
            ..SandboxPolicy::default()
        };
        let h = match label {
            "redb" => PluginHost::with_redb_storage(
                policy,
                BreakerConfig::default(),
                &tmp.path().join(format!("{label}.redb")),
            )
            .unwrap(),
            _ => PluginHost::new(policy, BreakerConfig::default()),
        };
        h.load_source(
            MANIFEST,
            r#"fn plugin_init() {
                    register_command("put", "do_put");
                    storage_set("k1", "x");
                }
                fn do_put(k, v) { storage_set(k, v); }"#,
        )
        .unwrap();
        // 键数上限：k1 已存在（plugin_init 建的），第二个键被拒
        let err = h
            .call_command("put", &[serde_json::json!("k2"), serde_json::json!("y")])
            .unwrap_err();
        assert!(err.to_string().contains("键数达到上限"), "后端 {label}");
        // 值大小上限（替换已有键不受键数限制，但受值大小限制）
        let big = "z".repeat(100);
        let err = h
            .call_command("put", &[serde_json::json!("k1"), serde_json::json!(big)])
            .unwrap_err();
        assert!(err.to_string().contains("值过大"), "后端 {label}");
    }
}

/// RedbStore 下的 devtools 路径：plugin_storage / delete_storage_key /
/// clear_plugin_storage 全部可用；storage_is_durable 报 true，宿主
/// 据此跳过 storage.json 落盘。
#[test]
fn redb_backend_devtools_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let h = PluginHost::with_redb_storage(
        SandboxPolicy::default(),
        BreakerConfig::default(),
        &tmp.path().join("devtools.redb"),
    )
    .unwrap();
    assert!(h.storage_is_durable());
    h.load_source(
        MANIFEST,
        r#"fn plugin_init() {
                register_command("put", "do_put");
                storage_set("a", 1);
                storage_set("b", "2");
            }
            fn do_put(k, v) { storage_set(k, v); }"#,
    )
    .unwrap();
    // 存储检查器列表（按键排序）
    let listing = h.plugin_storage("demo");
    assert_eq!(listing.len(), 2);
    assert_eq!(listing[0].0, "a");
    assert_eq!(listing[1].1, serde_json::json!("2"));
    // 逐键删除
    assert!(h.delete_storage_key("demo", "a"));
    assert!(!h.delete_storage_key("demo", "a"));
    assert_eq!(h.storage_key_count("demo"), 1);
    // 清空
    assert_eq!(h.clear_plugin_storage("demo"), 1);
    assert_eq!(h.plugin_storage("demo").len(), 0);
    // restore 在持久化后端下是 no-op（不污染 db）
    let mut map = HashMap::new();
    map.insert(("demo".to_string(), "x".to_string()), serde_json::json!(1));
    h.restore_storage(map);
    assert_eq!(h.storage_snapshot().len(), 0);
    // 脚本侧 storage_* 五函数在 redb 下照常工作
    h.call_command("put", &[serde_json::json!("c"), serde_json::json!(true)])
        .unwrap();
    assert_eq!(h.storage_key_count("demo"), 1);
}

#[test]
fn older_api_version_still_loads() {
    // 版本策略：宿主加 API 不升版本号，旧 manifest（api_version=1）继续可加载
    let h = host();
    h.load_source(MANIFEST, "fn plugin_init() {} fn f() { 1; }")
        .unwrap();
    assert_eq!(h.plugin_ids(), ["demo"]);
}

#[test]
fn fn_missing_hint_names_missing_permission() {
    let h = host();
    // 无 storage 权限：脚本调 storage_get → 函数不存在（gating），
    // 报错应反查出所需权限并提示，而不是裸的 Function not found。
    h.load_source(
        r#"id = "hint"
name = "Hint"
version = "0.1.0"
api_version = 1
permissions = ["commands"]
"#,
        r#"fn plugin_init() { register_command("peek", "do_peek"); }
               fn do_peek() { storage_get("k"); }"#,
    )
    .unwrap();
    let err = h.call_command("peek", &[]).unwrap_err();
    assert!(
        err.to_string().contains("storage") && err.to_string().contains("权限"),
        "应提示缺 storage 权限，实际: {err}"
    );
}

#[test]
fn unknown_permission_warns_at_load() {
    let h = host();
    h.load_source(
        r#"id = "typo"
name = "Typo"
version = "0.1.0"
api_version = 1
permissions = ["stoarge"]
"#,
        "fn plugin_init() {} fn f() { 1; }",
    )
    .unwrap(); // 只警告不拒绝（host_call 的 handler 权限是宿主自定义的）
    let logs = h.drain_logs();
    assert!(
        logs.iter()
            .any(|l| l.level == LogLevel::Warn && l.message.contains("stoarge"))
    );
}

#[test]
fn unknown_hook_event_warns_at_register() {
    let h = host();
    h.load_source(
        MANIFEST,
        r#"fn plugin_init() { register_hook("statup", "on_start"); }
               fn on_start() { 1; }"#,
    )
    .unwrap();
    // 拼写错误（statup）→ 警告；已知事件（startup）→ 无警告
    let logs = h.drain_logs();
    assert!(
        logs.iter()
            .any(|l| l.level == LogLevel::Warn && l.message.contains("statup"))
    );
}

#[test]
fn task_cancel_drops_result() {
    struct SlowDouble;
    impl crate::tasks::TaskRunner for SlowDouble {
        fn run(
            &self,
            _k: &str,
            p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            std::thread::sleep(std::time::Duration::from_millis(80));
            Ok(serde_json::json!({ "n": p["n"].as_i64().unwrap_or(0) * 2 }))
        }
    }
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#;
    let script = r#"
fn plugin_init() {
    register_command("fetch", "do_fetch");
    register_command("cancel", "do_cancel");
    storage_set("last_id", 0);
}
fn do_fetch(n) { let id = task_run("slow-double", #{ n: n }); storage_set("last_id", id); id; }
fn do_cancel() { task_cancel(storage_get("last_id")); }
fn on_task_done(res) { storage_set("got", res.value); }
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    h.set_task_runner(std::sync::Arc::new(SlowDouble));
    h.call_command("fetch", &[serde_json::json!(21)]).unwrap();
    h.call_command("cancel", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(160));
    h.poll_tasks();
    // 取消的任务结果不回投，storage 里没有 "got"
    assert!(
        !h.storage_snapshot()
            .contains_key(&("demo".into(), "got".into()))
    );
}

#[test]
fn dropped_task_result_leaves_warn_log() {
    struct InstantOk;
    impl crate::tasks::TaskRunner for InstantOk {
        fn run(
            &self,
            _k: &str,
            _p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            Ok(serde_json::json!(1))
        }
    }
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "commands"]
"#;
    // 没有 on_task_done：结果被丢弃但留警告
    let h = host();
    h.load_source(
        manifest,
        r#"fn plugin_init() { register_command("go", "do_go"); }
               fn do_go() { task_run("x", #{}); }"#,
    )
    .unwrap();
    h.set_task_runner(std::sync::Arc::new(InstantOk));
    h.call_command("go", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    h.poll_tasks();
    assert!(
        h.drain_logs()
            .iter()
            .any(|l| l.level == LogLevel::Warn && l.message.contains("on_task_done"))
    );
}

#[test]
fn accessors_match_registry_snapshot() {
    let h = host();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("plugin.toml"),
        r#"id = "filed"
name = "Filed"
version = "0.1.0"
api_version = 1
permissions = ["menu", "panel", "modal", "tray"]
"#,
    )
    .unwrap();
    std::fs::write(
        dir.path().join("main.rhai"),
        r#"
fn plugin_init() {
    register_menu("工具/你好", "on_menu");
    register_tray_item("插件/你好", "on_menu");
    register_panel("demo-panel", "render", "right");
    register_modal("demo-modal", "演示弹窗", "open_modal");
}
fn on_menu() { 1; }
fn render() { #{ type: "text", text: "hello" }; }
fn open_modal() { #{ text: "hi" }; }
"#,
    )
    .unwrap();
    h.load_dir(dir.path()).unwrap();
    assert_eq!(h.panels().len(), 1);
    assert_eq!(h.menus(false).len(), 1);
    assert_eq!(h.menus(true).len(), 1);
    assert_eq!(h.context_menus().len(), 0);
    assert!(h.modal_of("demo-modal").is_some());
    assert!(h.modal_of("nope").is_none());
    assert!(h.hook_targets("startup").is_empty());
}

#[test]
fn task_tag_and_pending_count() {
    struct Slow;
    impl crate::tasks::TaskRunner for Slow {
        fn run(
            &self,
            _k: &str,
            _p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            std::thread::sleep(std::time::Duration::from_millis(80));
            Ok(serde_json::json!({}))
        }
    }
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#;
    let script = r#"
fn plugin_init() {
    register_command("fetch", "do_fetch");
    register_command("pending", "do_pending");
    register_command("cancel", "do_cancel");
}
fn do_fetch(tag) { task_run("slow", #{}, tag); }
fn do_pending() { task_pending(); }
fn do_cancel() { task_cancel(storage_get("cancel_id")); }
fn on_task_done(res) { storage_set("got_" + res.tag, true); }
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    h.set_task_runner(std::sync::Arc::new(Slow));
    h.call_command("fetch", &[serde_json::json!("thumb")])
        .unwrap();
    h.call_command("fetch", &[serde_json::json!("")]).unwrap();
    // 两个任务在跑：task_pending() = 2
    assert_eq!(
        h.call_command("pending", &[]).unwrap(),
        serde_json::json!(2)
    );
    std::thread::sleep(std::time::Duration::from_millis(160));
    assert_eq!(h.poll_tasks().len(), 2);
    // 回投后归零；res.tag 透传到脚本（空串 tag 也照写 got_ 前缀键）
    assert_eq!(
        h.call_command("pending", &[]).unwrap(),
        serde_json::json!(0)
    );
    let snap = h.storage_snapshot();
    assert_eq!(
        snap[&("demo".into(), "got_thumb".into())],
        serde_json::json!(true)
    );
    assert_eq!(
        snap[&("demo".into(), "got_".into())],
        serde_json::json!(true)
    );
}

#[test]
fn task_pending_counts_cancelled_task_gone() {
    struct Slow;
    impl crate::tasks::TaskRunner for Slow {
        fn run(
            &self,
            _k: &str,
            _p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            std::thread::sleep(std::time::Duration::from_millis(80));
            Ok(serde_json::json!({}))
        }
    }
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#;
    let script = r#"
fn plugin_init() {
    register_command("fetch", "do_fetch");
    register_command("pending", "do_pending");
    register_command("cancel", "do_cancel");
}
fn do_fetch() { let id = task_run("slow", #{}); storage_set("id", id); id; }
fn do_pending() { task_pending(); }
fn do_cancel() { task_cancel(storage_get("id")); }
fn on_task_done(res) { storage_set("got", true); }
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    h.set_task_runner(std::sync::Arc::new(Slow));
    h.call_command("fetch", &[]).unwrap();
    assert_eq!(
        h.call_command("pending", &[]).unwrap(),
        serde_json::json!(1)
    );
    h.call_command("cancel", &[]).unwrap();
    // 取消后 pending 计数立即下降（cancel 摘除 pending 记录）
    assert_eq!(
        h.call_command("pending", &[]).unwrap(),
        serde_json::json!(0)
    );
    std::thread::sleep(std::time::Duration::from_millis(160));
    h.poll_tasks();
    // 取消的任务不回投
    assert!(
        !h.storage_snapshot()
            .contains_key(&("demo".into(), "got".into()))
    );
}

#[test]
fn structured_error_map_reaches_script_and_err_code() {
    struct MapErr;
    impl crate::tasks::TaskRunner for MapErr {
        fn run(
            &self,
            _k: &str,
            _p: &serde_json::Value,
        ) -> Result<serde_json::Value, serde_json::Value> {
            Err(serde_json::json!({
                "code": "SS_NO_CRED",
                "message": "未配置 Steam API key"
            }))
        }
    }
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["tasks", "storage", "commands"]
"#;
    let script = r#"
fn plugin_init() {
    register_command("fetch", "do_fetch");
    register_command("code", "do_code");
}
fn do_fetch() { task_run("x", #{}); }
fn do_code(k) { storage_set("code", err_code(storage_get("err_res"))); k; }
fn on_task_done(res) {
    storage_set("err_res", res);
    storage_set("error_is_map", type_of(res.error) == "map");
}
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    h.set_task_runner(std::sync::Arc::new(MapErr));
    h.call_command("fetch", &[]).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(60));
    assert_eq!(h.poll_tasks().len(), 1);
    let snap = h.storage_snapshot();
    // 结构化错误以 map 形态到达脚本
    assert_eq!(
        snap[&("demo".into(), "error_is_map".into())],
        serde_json::json!(true)
    );
    assert_eq!(
        snap[&("demo".into(), "err_res".to_string())]["error"]["code"],
        "SS_NO_CRED"
    );
    // err_code 从 on_task_done 收到的 map 里取 error.code
    h.call_command("code", &[serde_json::json!("")]).unwrap();
    assert_eq!(
        h.storage_snapshot()[&("demo".into(), "code".into())],
        serde_json::json!("SS_NO_CRED")
    );
}

#[test]
fn err_code_three_shapes() {
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["commands"]
"#;
    let script = r#"
fn plugin_init() { register_command("probe", "do_probe"); }
fn do_probe(kind) {
    if kind == "ok" { err_code(#{ ok: true, value: 1 }) }
    else if kind == "string" { err_code(#{ ok: false, error: "网络炸了" }) }
    else if kind == "map-code" { err_code(#{ ok: false, error: #{ code: "E1", message: "m" } }) }
    else if kind == "map-no-code" { err_code(#{ ok: false, error: #{ message: "只有 message" } }) }
    else { err_code(#{ ok: false, error: #{} }) }
}
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    // ok=true → ""
    assert_eq!(
        h.call_command("probe", &[serde_json::json!("ok")]).unwrap(),
        ""
    );
    // error 是 string → 原样
    assert_eq!(
        h.call_command("probe", &[serde_json::json!("string")])
            .unwrap(),
        "网络炸了"
    );
    // error 是 map → code 优先
    assert_eq!(
        h.call_command("probe", &[serde_json::json!("map-code")])
            .unwrap(),
        "E1"
    );
    // map 无 code → message 兜底
    assert_eq!(
        h.call_command("probe", &[serde_json::json!("map-no-code")])
            .unwrap(),
        "只有 message"
    );
    // 都没有 → ""
    assert_eq!(
        h.call_command("probe", &[serde_json::json!("empty")])
            .unwrap(),
        ""
    );
}

#[test]
fn storage_get_or_returns_default_when_missing() {
    let manifest = r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = ["commands", "storage"]
"#;
    let script = r#"
fn plugin_init() { register_command("probe", "do_probe"); }
fn do_probe() {
    storage_set("exists", "真值");
    #{
        hit: storage_get_or("exists", "默认"),
        miss_str: storage_get_or("missing", "默认"),
        miss_map: storage_get_or("missing", #{ a: 1 }),
    };
}
"#;
    let h = host();
    h.load_source(manifest, script).unwrap();
    assert_eq!(
        h.call_command("probe", &[]).unwrap(),
        serde_json::json!({
            "hit": "真值",
            "miss_str": "默认",
            "miss_map": { "a": 1 },
        })
    );
}
