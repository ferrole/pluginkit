//! 宿主侧扩展的回归：权限登记（不再告警 + 缺权限诊断指向宿主权限）、
//! 自定义扩展点种类（`register_extension`）、自定义存储后端注入、任务回投
//! 的唤醒回调。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::Duration;

use pluginkit::storage::{MemoryStore, StorageMap, StorageStore};
use pluginkit::{BreakerConfig, EngineCtx, LogLevel, PluginHost, SandboxPolicy, TaskRunner};
use rhai::INT;
use serde_json::{Value, json};

fn manifest(id: &str, permissions: &str) -> String {
    format!("id = \"{id}\"\nname = \"{id}\"\npermissions = [{permissions}]\n")
}

/// 取走全部 WARN 日志的文本（取走即清空，后续断言只看新产生的）。
fn warn_logs(h: &PluginHost) -> Vec<String> {
    h.take_logs()
        .iter()
        .filter(|l| l.level == LogLevel::Warn)
        .map(|l| l.message.clone())
        .collect()
}

// ---- 权限登记 ----

#[test]
fn host_permission_silences_warning_and_points_diagnostic() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    // 没登记的宿主权限：仍然在加载期告警（拦拼写错误）
    h.load_source(&manifest("unregistered", "\"web\""), "fn f() { 1; }")
        .unwrap();
    assert!(
        warn_logs(&h)
            .iter()
            .any(|m| m.contains("未知权限 [\"web\"]")),
        "未登记的宿主权限应当告警"
    );
    h.unload("unregistered").unwrap();

    h.register_permission("math", &["host_add"], "宿主数学函数");
    h.add_engine_hook(Arc::new(
        |engine: &mut rhai::Engine, ctx: &EngineCtx<'_>| {
            if ctx.permissions.contains("math") {
                engine.register_fn("host_add", |a: INT, b: INT| a + b);
            }
        },
    ));
    let script = "fn sum(a, b) { host_add(a, b) }";
    h.load_source(&manifest("granted", "\"math\""), script)
        .unwrap();
    h.load_source(&manifest("denied", ""), script).unwrap();
    let warns = warn_logs(&h);
    assert!(
        !warns.iter().any(|m| m.contains("未知权限")),
        "登记过的权限不应再告警: {warns:?}"
    );
    assert_eq!(
        h.call_plugin_fn("granted", "sum", &[json!(2), json!(3)])
            .unwrap(),
        json!(5)
    );
    // 没申请：诊断指向宿主登记的那个权限
    let err = h
        .call_plugin_fn("denied", "sum", &[json!(2), json!(3)])
        .unwrap_err();
    assert!(err.to_string().contains("申请 \"math\" 权限"), "{err}");
}

#[test]
fn handler_permission_counts_as_known_without_registration() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.set_host_handler(
        "query",
        "db",
        Arc::new(|_pid: &str, payload: &Value| Ok(payload.clone())),
    );
    h.load_source(
        &manifest("demo", "\"db\""),
        r#"fn q() { host_call("query", #{ a: 1 }); }"#,
    )
    .unwrap();
    let warns = warn_logs(&h);
    assert!(warns.is_empty(), "处理器权限应自动视为已知: {warns:?}");
    assert_eq!(
        h.call_plugin_fn("demo", "q", &[]).unwrap(),
        json!({ "a": 1 })
    );
}

// ---- 自定义扩展点种类 ----

const WEB_PLUGIN: &str = r#"
fn plugin_init() {
    register_extension("route", "on_games", #{ method: "GET", path: "/games" });
    register_extension("cron", "hourly", "on_hourly", #{ every_secs: 3600 });
}
fn on_games() { 1; }
fn on_hourly() { 2; }
"#;

#[test]
fn extension_kinds_register_gate_and_follow_plugin_lifecycle() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.register_extension_kind("route", "web");
    h.register_extension_kind("cron", "schedule");
    h.load_source(&manifest("webby", "\"web\", \"schedule\""), WEB_PLUGIN)
        .unwrap();
    // 缺种类所声明的权限：登记被拒，plugin_init 随之失败
    let err = h
        .load_source(&manifest("plain", "\"web\""), WEB_PLUGIN)
        .unwrap_err();
    assert!(err.to_string().contains("需要权限 [\"schedule\"]"), "{err}");
    // 种类声明的权限自动已知
    let warns = warn_logs(&h);
    assert!(
        !warns.iter().any(|m| m.contains("未知权限")),
        "种类声明的权限应自动已知: {warns:?}"
    );

    let routes = h.extensions_of("route");
    assert_eq!(routes.len(), 1);
    assert_eq!(routes[0].plugin_id, "webby");
    assert_eq!(routes[0].fn_name, "on_games");
    assert!(routes[0].id.is_empty());
    assert_eq!(routes[0].opts, json!({ "method": "GET", "path": "/games" }));
    let cron = h.extensions_of("cron");
    assert_eq!(
        (cron[0].id.as_str(), cron[0].fn_name.as_str()),
        ("hourly", "on_hourly")
    );
    // 宿主路由：按登记回调插件函数
    assert_eq!(
        h.call_plugin_fn(&routes[0].plugin_id, &routes[0].fn_name, &[])
            .unwrap(),
        json!(1)
    );

    // 禁用即摘除，启用后随 plugin_init 重新登记
    h.disable("webby", "test").unwrap();
    assert!(h.extensions_of("route").is_empty());
    assert!(h.extensions_of("cron").is_empty());
    h.enable("webby").unwrap();
    assert_eq!(h.extensions_of("cron").len(), 1);

    // 卸载即摘除，id 随之释放
    h.unload("webby").unwrap();
    assert!(h.extensions_of("cron").is_empty());
}

#[test]
fn extension_registration_errors_guide_the_author() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.register_extension_kind("cron", "schedule");
    let first = r#"
fn plugin_init() { register_extension("cron", "tick", "f", #{}); }
fn f() { 1; }
"#;
    h.load_source(&manifest("first", "\"schedule\""), first)
        .unwrap();
    h.load_source(
        &manifest("second", "\"schedule\""),
        r#"
fn unknown_kind() { register_extension("krone", "f", #{}); }
fn dup() { register_extension("cron", "tick", "f", #{}); }
fn own_dup() { register_extension("cron", "own", "f", #{}); register_extension("cron", "own", "f", #{}); }
fn bad_opts() { register_extension("cron", "f", [1, 2]); }
fn unit_opts() { register_extension("cron", "u", "f", ()); }
fn f() { 1; }
"#,
    )
    .unwrap();

    let err = h.call_plugin_fn("second", "unknown_kind", &[]).unwrap_err();
    assert!(
        err.to_string().contains("未知的扩展点种类 \"krone\""),
        "{err}"
    );
    assert!(err.to_string().contains("\"cron\""), "{err}");
    // 别的插件占着 "tick"：登记照样成功，id 改成 `tick@second` 并返回给脚本
    assert_eq!(
        h.call_plugin_fn("second", "dup", &[]).unwrap(),
        json!("tick@second")
    );
    // 同一插件重复登记同一个 id 才是脚本错误
    let err = h.call_plugin_fn("second", "own_dup", &[]).unwrap_err();
    assert!(err.to_string().contains("\"own\" 已被注册"), "{err}");
    let err = h.call_plugin_fn("second", "bad_opts", &[]).unwrap_err();
    assert!(err.to_string().contains("opts 必须是 object map"), "{err}");
    // `()` = 没有选项：归一成空 map
    h.call_plugin_fn("second", "unit_opts", &[]).unwrap();
    let cron = h.extensions_of("cron");
    assert_eq!(cron.len(), 4);
    assert_eq!(cron[3].id, "u");
    assert_eq!(cron[3].opts, json!({}));
}

#[test]
fn register_extension_absent_until_a_kind_is_registered() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        &manifest("demo", "\"commands\""),
        "fn f() { register_extension(\"route\", \"f\", #{}); }",
    )
    .unwrap();
    let err = h.call_plugin_fn("demo", "f", &[]).unwrap_err();
    assert!(err.to_string().contains("register_extension"), "{err}");
    // 登记种类后对已加载的插件不追溯：重载才生效
    h.register_extension_kind("route", "commands");
    assert!(h.call_plugin_fn("demo", "f", &[]).is_err());
    h.reload_script(
        "demo",
        r#"fn f() { register_extension("route", "f", #{}); }"#,
    )
    .unwrap();
    h.call_plugin_fn("demo", "f", &[]).unwrap();
    assert_eq!(h.extensions_of("route").len(), 1);
}

/// 初始化中途失败的插件不上架：它失败前登记的扩展点（内置的与自定义的
/// 一样）不能留在注册表里。
#[test]
fn failed_init_leaves_no_registrations_behind() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.register_extension_kind("cron", "schedule");
    let script = r#"
fn plugin_init() {
    register_command("half", "f");
    register_hook("startup", "f");
    register_extension("cron", "tick", "f", #{});
    throw "init failed";
}
fn f() { 1; }
"#;
    let demo_manifest = manifest("demo", "\"commands\", \"hooks\", \"schedule\"");
    assert!(h.load_source(&demo_manifest, script).is_err());
    assert!(h.plugin_ids().is_empty());
    let reg = h.registry_snapshot();
    assert!(reg.command("half").is_none());
    assert!(reg.hooks_for("startup").is_empty());
    assert!(h.extensions_of("cron").is_empty());

    // 重新启用时同理：重跑初始化失败 → 留在禁用态，且不留半截登记
    let flaky = r#"
fn plugin_init() {
    register_command("half", "f");
    if storage_get_or("boots", 0) > 0 { throw "second init fails"; }
    storage_set("boots", 1);
}
fn f() { 1; }
"#;
    h.load_source(&manifest("flaky", "\"commands\", \"storage\""), flaky)
        .unwrap();
    assert!(h.registry_snapshot().command("half").is_some());
    h.disable("flaky", "test").unwrap();
    assert!(h.enable("flaky").is_err());
    assert!(matches!(
        h.plugin_state("flaky"),
        Some(pluginkit::PluginState::Disabled { .. })
    ));
    assert!(h.registry_snapshot().command("half").is_none());
}

// ---- 自定义存储后端 ----

/// 包一层内存表并统计写次数：宿主自定义后端的最小形态。
struct CountingStore {
    inner: MemoryStore,
    writes: Arc<AtomicUsize>,
}

impl StorageStore for CountingStore {
    fn get(&self, ns: &(String, String)) -> Option<Value> {
        self.inner.get(ns)
    }
    fn contains_key(&self, ns: &(String, String)) -> bool {
        self.inner.contains_key(ns)
    }
    fn set(&mut self, ns: (String, String), value: Value) {
        self.writes.fetch_add(1, Ordering::SeqCst);
        self.inner.set(ns, value);
    }
    fn delete(&mut self, ns: &(String, String)) -> bool {
        self.inner.delete(ns)
    }
    fn keys_for(&self, plugin_id: &str) -> Vec<String> {
        self.inner.keys_for(plugin_id)
    }
    fn count_keys_for(&self, plugin_id: &str) -> usize {
        self.inner.count_keys_for(plugin_id)
    }
    fn retain_plugin(&mut self, plugin_id: &str) -> usize {
        self.inner.retain_plugin(plugin_id)
    }
    fn len(&self) -> usize {
        self.inner.len()
    }
    fn snapshot(&self) -> StorageMap {
        self.inner.snapshot()
    }
    fn is_durable(&self) -> bool {
        self.inner.is_durable()
    }
}

#[test]
fn custom_storage_backend_serves_script_and_host_apis() {
    let writes = Arc::new(AtomicUsize::new(0));
    let h = PluginHost::with_storage(
        SandboxPolicy::default(),
        BreakerConfig::default(),
        CountingStore {
            inner: MemoryStore::new(),
            writes: Arc::clone(&writes),
        },
    );
    h.load_source(
        &manifest("demo", "\"storage\""),
        r#"
fn put(k, v) { storage_set(k, v); }
fn get(k) { storage_get(k); }
"#,
    )
    .unwrap();
    h.call_plugin_fn("demo", "put", &[json!("a"), json!(1)])
        .unwrap();
    assert_eq!(
        h.call_plugin_fn("demo", "get", &[json!("a")]).unwrap(),
        json!(1)
    );
    assert_eq!(writes.load(Ordering::SeqCst), 1);
    assert_eq!(
        h.storage_snapshot(),
        [(("demo".into(), "a".into()), json!(1))].into()
    );
}

// ---- 任务回投的唤醒回调 ----

struct Job;
impl TaskRunner for Job {
    fn run(&self, _kind: &str, _payload: &Value) -> Result<Value, Value> {
        Ok(json!({ "ok": true }))
    }
    fn run_with_progress(
        &self,
        kind: &str,
        payload: &Value,
        progress: &dyn Fn(f64, String),
    ) -> Result<Value, Value> {
        progress(0.5, "half".into());
        self.run(kind, payload)
    }
}

#[test]
fn wake_fn_drives_the_pump_without_periodic_polling() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.add_task_runner("job", Arc::new(Job));
    h.load_source(
        &manifest("demo", "\"commands\", \"tasks\", \"storage\""),
        r#"
fn plugin_init() { register_command("kick", "kick"); }
fn kick(n) { for i in 0..n { task_run("job", #{ i: i }, "job"); } }
fn on_task_progress(res) { storage_set("progress", storage_get_or("progress", 0) + 1); }
fn on_task_done(res) { storage_set("done", storage_get_or("done", 0) + 1); }
fn counts() {
    #{ progress: storage_get_or("progress", 0), done: storage_get_or("done", 0) };
}
"#,
    )
    .unwrap();
    let (tx, rx) = mpsc::channel::<()>();
    h.set_task_wake_fn(Some(Arc::new(move || {
        let _ = tx.send(());
    })));

    // 不轮询：等唤醒。每个任务一次进度 + 一次结果 = 两次
    h.call_command("kick", &[json!(3)]).unwrap();
    for _ in 0..6 {
        rx.recv_timeout(Duration::from_secs(5)).unwrap();
    }
    assert_eq!(h.poll_tasks().len(), 3);
    assert_eq!(
        h.call_plugin_fn("demo", "counts", &[]).unwrap(),
        json!({ "progress": 3, "done": 3 })
    );

    // 撤掉回调后不再通知（结果照常入队，泵一下仍有）
    h.set_task_wake_fn(None);
    h.call_command("kick", &[json!(1)]).unwrap();
    std::thread::sleep(Duration::from_millis(50));
    assert!(rx.try_recv().is_err());
    assert_eq!(h.poll_tasks().len(), 1);
}
