//! 可观测性：稳定的错误码、按函数的调用统计、事件队列的唤醒回调。

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak, mpsc};
use std::time::{Duration, Instant};

use pluginkit::{BreakerConfig, HostEvent, PluginError, PluginHost, SandboxPolicy};
use serde_json::json;

const MANIFEST: &str = "id = \"p\"\nname = \"p\"\npermissions = [\"commands\"]\n";

const SCRIPT: &str = r#"
fn plugin_init() {
    register_command("say", "say");
    register_command("boom", "boom");
}
fn say() { "hi"; }
fn boom() { throw "bad"; }
"#;

fn host(policy: SandboxPolicy, breaker: BreakerConfig) -> PluginHost {
    let host = PluginHost::new(policy, breaker);
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host
}

const LIMITS_SCRIPT: &str = r#"
fn plugin_init() {
    register_command("busy", "busy");
    register_command("fill", "fill");
}
fn busy() { let x = 0; while true { x += 1; } }
fn fill() { let a = []; for i in 0..200 { a += [i]; } a.len() }
"#;

fn limits_host(policy: SandboxPolicy, breaker: BreakerConfig) -> PluginHost {
    let host = PluginHost::new(policy, breaker);
    host.load_source(
        "id = \"limits\"\nname = \"limits\"\npermissions = [\"commands\"]\n",
        LIMITS_SCRIPT,
    )
    .unwrap();
    host
}

fn stat(host: &PluginHost, function: &str) -> pluginkit::CallStats {
    host.call_stats("p").unwrap().functions[function]
}

#[test]
fn error_codes_are_stable() {
    let h = host(SandboxPolicy::default(), BreakerConfig::default());

    h.call_command("boom", &[]).unwrap_err();
    let err = h.call_plugin_fn("p", "nope", &[]).unwrap_err();
    assert_eq!(err.code(), "fn_missing");
    let err = h.call_plugin_fn("ghost", "say", &[]).unwrap_err();
    assert_eq!(err.code(), "not_loaded");

    // 扩展点熔断：命令不再执行
    let err = h.call_command("no such command", &[]).unwrap_err();
    assert_eq!(err.code(), "fn_missing");

    h.disable("p", "test").unwrap();
    let err = h.call_plugin_fn("p", "say", &[]).unwrap_err();
    assert_eq!(err.code(), "not_loaded");
}

#[test]
fn error_codes_tell_timeout_limit_and_tripped_apart() {
    let policy = SandboxPolicy {
        max_operations: u64::MAX,
        max_array_size: 100,
        call_timeout: Some(Duration::from_millis(50)),
        ..SandboxPolicy::default()
    };
    let h = limits_host(
        policy.clone(),
        BreakerConfig {
            max_errors: 100,
            window: Duration::from_secs(60),
        },
    );

    let err = h.call_plugin_fn("limits", "busy", &[]).unwrap_err();
    assert!(matches!(err, PluginError::Timeout { .. }), "实际: {err:?}");
    assert_eq!(err.code(), "timeout");

    let err = h.call_plugin_fn("limits", "fill", &[]).unwrap_err();
    assert!(matches!(err, PluginError::Limit { .. }), "实际: {err:?}");
    assert_eq!(err.code(), "limit.data");

    // 一次运行错误就熔断这个扩展点（阈值 1）；熔断后不执行脚本
    let h = limits_host(
        policy,
        BreakerConfig {
            max_errors: 1,
            window: Duration::from_secs(60),
        },
    );
    let _ = h.call_command("busy", &[]).unwrap_err();
    assert!(matches!(
        h.tripped_sites("limits").as_slice(),
        [(site, _)] if site.contains("busy")
    ));
    let err = h.call_command("busy", &[]).unwrap_err();
    assert!(matches!(err, PluginError::Tripped { .. }), "实际: {err:?}");
    assert_eq!(err.code(), "tripped");
    // 插件的其余部分照常
    assert_eq!(
        h.call_plugin_fn("limits", "fill", &[]).unwrap_err().code(),
        "limit.data"
    );

    // 包装层取内层的码：目录里没有 plugin.toml
    let dir = tempfile::tempdir().unwrap();
    let err = h.load_dir(dir.path()).unwrap_err();
    assert!(matches!(err, PluginError::At { .. }), "实际: {err:?}");
    assert_eq!(err.code(), "io");
}

#[test]
fn call_stats_are_per_function_and_include_lifecycle_hooks() {
    let h = host(SandboxPolicy::default(), BreakerConfig::default());
    assert!(h.call_stats("ghost").is_none());

    // 装载时跑过一次 plugin_init
    assert_eq!(stat(&h, "plugin_init").calls, 1);
    assert_eq!(h.call_stats("p").unwrap().total().calls, 1);

    h.call_command("say", &[]).unwrap();
    h.call_command("say", &[]).unwrap();
    h.call_command("boom", &[]).unwrap_err();

    let say = stat(&h, "say");
    assert_eq!((say.calls, say.errors, say.failures), (2, 0, 0));
    assert!(say.max_time > Duration::ZERO);
    assert!(say.max_time <= say.total_time);
    assert_eq!(say.avg_time(), say.total_time.checked_div(2));

    let boom = stat(&h, "boom");
    assert_eq!((boom.calls, boom.errors, boom.failures), (1, 1, 1));

    // 没执行脚本就返回的调用不计
    h.call_plugin_fn("p", "nope", &[]).unwrap_err();
    let total = h.call_stats("p").unwrap().total();
    assert_eq!((total.calls, total.errors, total.failures), (4, 1, 1));
    assert!(!h.call_stats("p").unwrap().functions.contains_key("nope"));

    // 重新启用再跑一次 plugin_init；统计不清零
    h.disable("p", "test").unwrap();
    h.enable("p").unwrap();
    assert_eq!(stat(&h, "plugin_init").calls, 2);
    assert_eq!(stat(&h, "say").calls, 2);

    // 热重载换了实例：从头计
    h.reload_script("p", SCRIPT).unwrap();
    let stats = h.call_stats("p").unwrap();
    assert_eq!(stats.total().calls, 1);
    assert!(!stats.functions.contains_key("say"));
}

/// 一组 tracing 字段：名字和格式化后的值。
type Attrs = Vec<(&'static str, String)>;
/// 级别、所属 span 的下标（None = 不在任何 span 里）、字段。
type Event = (tracing::Level, Option<usize>, Attrs);

/// 最小订阅者：记下每个 span 的名字和字段、每个事件所属的 span 和字段。
#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Recorded>>);

#[derive(Default)]
struct Recorded {
    spans: Vec<(&'static str, Attrs)>,
    events: Vec<Event>,
}

thread_local! {
    /// 本线程正待在里面的 span（下标）。全局只有一个订阅者，各测试线程
    /// 同时进出各自的 span，不能共用一个槽位。
    static ENTERED: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[derive(Default)]
struct FieldVisitor(Attrs);

impl tracing::field::Visit for FieldVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.0.push((field.name(), format!("{value:?}")));
    }
}

impl FieldVisitor {
    fn collect(visit: impl FnOnce(&mut Self)) -> Attrs {
        let mut visitor = Self::default();
        visit(&mut visitor);
        visitor.0
    }
}

fn lock(state: &Arc<Mutex<Recorded>>) -> std::sync::MutexGuard<'_, Recorded> {
    // 测试断言失败时会在这个锁里 panic；不让中毒连带拖垮同进程的其他测试
    state
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl tracing::Subscriber for Recorder {
    fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
        true
    }
    fn register_callsite(&self, _: &tracing::Metadata<'_>) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::always()
    }
    fn new_span(&self, attrs: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        let name = attrs.metadata().name();
        let attrs = FieldVisitor::collect(|visitor| attrs.record(visitor));
        let mut state = lock(&self.0);
        state.spans.push((name, attrs));
        tracing::span::Id::from_u64(state.spans.len() as u64)
    }
    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
    fn event(&self, event: &tracing::Event<'_>) {
        let attrs = FieldVisitor::collect(|visitor| event.record(visitor));
        let current = ENTERED.with(|entered| entered.borrow().last().copied());
        lock(&self.0)
            .events
            .push((*event.metadata().level(), current, attrs));
    }
    fn enter(&self, id: &tracing::span::Id) {
        ENTERED.with(|entered| entered.borrow_mut().push(id.into_u64() as usize - 1));
    }
    fn exit(&self, _: &tracing::span::Id) {
        ENTERED.with(|entered| {
            entered.borrow_mut().pop();
        });
    }
}

fn field<'a>(attrs: &'a Attrs, name: &str) -> &'a str {
    attrs
        .iter()
        .find(|(key, _)| *key == name)
        .map(|(_, value)| value.as_str())
        .unwrap_or_else(|| panic!("缺少字段 {name}: {attrs:?}"))
}

#[test]
fn each_call_is_one_tracing_span_with_its_error_code() {
    // 全局订阅者：tracing 按调用点缓存「收不收」，线程局部的订阅者看不到
    // 同进程里别的测试已经碰过的调用点。别的测试的输出也会进来，下面按
    // 插件 id 区分，所以这个测试用独立的 id。
    let recorder = Recorder::default();
    tracing::subscriber::set_global_default(recorder.clone()).unwrap();

    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        "id = \"traced\"\nname = \"traced\"\npermissions = [\"commands\"]\n",
        SCRIPT,
    )
    .unwrap();
    h.call_command("say", &[]).unwrap();
    let _ = h.call_command("boom", &[]).unwrap_err();
    let state = lock(&recorder.0);

    // 一次调用一个 span：带插件 id 和函数名。装载时的 plugin_init 也是。
    let traced = |attrs: &Attrs| field(attrs, "plugin") == "\"traced\"";
    let calls: Vec<_> = state
        .spans
        .iter()
        .enumerate()
        .filter(|(_, (name, fields))| *name == "pluginkit.call" && traced(fields))
        .collect();
    assert_eq!(calls.len(), 3, "{:?}", state.spans);
    for ((_, (_, fields)), function) in calls.iter().zip(["plugin_init", "say", "boom"]) {
        assert_eq!(field(fields, "function"), format!("\"{function}\""));
    }

    // 每个 span 里各有一条收尾事件：错误码和耗时
    for ((index, _), code) in calls.iter().zip(["ok", "ok", "runtime"]) {
        let (_, _, fields) = state
            .events
            .iter()
            .find(|(level, parent, _)| *level == tracing::Level::DEBUG && *parent == Some(*index))
            .unwrap_or_else(|| panic!("span {index} 里没有收尾事件: {:?}", state.events));
        assert_eq!(field(fields, "code"), format!("\"{code}\""));
        assert!(field(fields, "elapsed_us").parse::<u64>().is_ok());
    }
}

/// 同一个渲染函数被两个界面共用：按扩展点看得出是哪个界面在出错。
#[test]
fn call_stats_are_kept_per_site_and_count_queue_time() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        "id = \"p\"\nname = \"p\"\npermissions = [\"commands\"]\n",
        r#"
fn slow() { let x = 0; for i in 0..100000 { x += i; } x; }
"#,
    )
    .unwrap();
    for _ in 0..3 {
        h.call_plugin_fn_at("p", "面板 good", "slow", &[], None)
            .unwrap();
    }
    let err = h
        .call_plugin_fn_at("p", "面板 bad", "missing", &[], None)
        .unwrap_err();
    assert_eq!(err.code(), "fn_missing");

    let stats = h.call_stats("p").unwrap();
    // 按函数：slow 三次，missing 一次（函数不存在，不是运行错误，不计熔断）
    assert_eq!(stats.functions["slow"].calls, 3);
    assert_eq!(stats.functions["missing"].errors, 1);
    // 按扩展点：good 的三次都成功；出错的是 bad 这个界面
    let good = stats.sites["面板 good"];
    assert_eq!((good.calls, good.errors), (3, 0));
    let bad = stats.sites["面板 bad"];
    assert_eq!((bad.calls, bad.errors, bad.failures), (1, 1, 0));
    assert!(
        !stats.sites.contains_key("slow"),
        "不带归属的调用不进扩展点统计"
    );
    // 扩展点的时长包着脚本的时长
    assert!(good.total_time >= stats.functions["slow"].total_time);

    // 排队时间：另一个线程占着这个插件的执行锁时发起调用，要等它跑完
    let h = Arc::new(h);
    let (h1, h2) = (Arc::clone(&h), Arc::clone(&h));
    let (started_tx, started_rx) = mpsc::channel();
    let occupant = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        h1.call_plugin_fn("p", "slow", &[]).unwrap();
    });
    started_rx.recv().unwrap();
    // 两个调用几乎同时开始、每个都要跑几毫秒：后拿到执行锁的那个一定排过队
    let queued = std::thread::spawn(move || h2.call_plugin_fn("p", "slow", &[]).unwrap());
    occupant.join().unwrap();
    queued.join().unwrap();
    let queue_time = h.call_stats("p").unwrap().functions["slow"].queue_time;
    assert!(
        queue_time > Duration::ZERO,
        "第二次调用应排过队: {queue_time:?}"
    );
}

#[test]
fn state_overflow_counts_as_failure() {
    let policy = SandboxPolicy {
        max_state_bytes: 2_000,
        ..SandboxPolicy::default()
    };
    let h = PluginHost::new(
        policy,
        BreakerConfig {
            max_errors: 10,
            window: Duration::from_secs(60),
        },
    );
    h.load_source(
        MANIFEST,
        r#"
let acc = "";
let chunk = "xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";
fn plugin_init() { register_command("grow", "grow"); }
fn grow(n) { for i in 0..n { acc += chunk; } }
fn ping() { "pong"; }
"#,
    )
    .unwrap();

    let err = h.call_command("grow", &[json!(40)]).unwrap_err();
    assert!(
        matches!(err, PluginError::Limit { kind: "state", .. }),
        "实际: {err:?}"
    );
    assert_eq!(err.code(), "limit.state");
    let grow = stat(&h, "grow");
    assert_eq!((grow.calls, grow.errors, grow.failures), (1, 1, 1));

    // 超限后重新初始化：plugin_init 多跑了一次，统计延续
    assert_eq!(stat(&h, "plugin_init").calls, 2);
    h.call_plugin_fn("p", "ping", &[]).unwrap();
    assert_eq!(stat(&h, "ping").calls, 1);
}

#[test]
fn stats_do_not_wait_for_in_flight_calls() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let entered = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&entered);
    h.set_host_handler(
        "sleep",
        "slow",
        Arc::new(move |_: &str, payload: &serde_json::Value| {
            counter.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(payload["ms"].as_u64().unwrap_or(0)));
            Ok(json!(null))
        }),
    );
    h.load_source(
        "id = \"p\"\nname = \"p\"\npermissions = [\"slow\"]\n",
        r#"fn slow() { host_call("sleep", #{ ms: 300 }); "done"; }"#,
    )
    .unwrap();

    let h = Arc::new(h);
    let caller = {
        let h = Arc::clone(&h);
        std::thread::spawn(move || h.call_plugin_fn("p", "slow", &[]))
    };
    while entered.load(Ordering::SeqCst) == 0 {
        std::thread::sleep(Duration::from_millis(1));
    }

    // 调用进行中：统计读得到，而且不排在它后面（在途的这次还没记上）
    let t0 = Instant::now();
    let stats = h.call_stats("p").unwrap();
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "统计查询被在途调用挡住了"
    );
    assert_eq!(stats.total().calls, 0);
    assert!(!stats.functions.contains_key("slow"));

    assert_eq!(caller.join().unwrap().unwrap(), json!("done"));
    assert_eq!(stat(&h, "slow").calls, 1);
    assert!(stat(&h, "slow").total_time >= Duration::from_millis(200));
}

#[test]
fn event_wake_fn_fires_on_enqueue_and_catches_up_on_install() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let (tx, rx) = mpsc::channel::<()>();
    // 装回调之前入队的 Loaded：装上时补发一次，且只一次
    h.load_source(MANIFEST, SCRIPT).unwrap();
    h.set_event_wake_fn(Some(Arc::new(move || {
        let _ = tx.send(());
    })));
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(rx.try_recv().is_err());

    // 之后每入队一个事件调一次
    h.disable("p", "test").unwrap();
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    h.enable("p").unwrap();
    rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(
        h.drain_events()
            .into_iter()
            .map(|e| match e {
                HostEvent::Loaded { .. } => "loaded",
                HostEvent::Disabled { .. } => "disabled",
                HostEvent::Enabled { .. } => "enabled",
                _ => "other",
            })
            .collect::<Vec<_>>(),
        ["loaded", "disabled", "enabled"]
    );

    // 撤掉之后不再调
    h.set_event_wake_fn(None);
    h.disable("p", "test").unwrap();
    assert!(rx.try_recv().is_err());
    assert_eq!(h.drain_events().len(), 1);
}

#[test]
fn wake_fn_can_drain_events_while_a_plugin_call_is_in_progress() {
    let h = Arc::new(PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 1,
            window: Duration::from_secs(60),
        },
    ));
    let (tx, rx) = mpsc::channel::<Vec<HostEvent>>();
    let weak: Weak<PluginHost> = Arc::downgrade(&h);
    h.set_event_wake_fn(Some(Arc::new(move || {
        let events = weak.upgrade().map(|h| h.drain_events()).unwrap_or_default();
        let _ = tx.send(events);
    })));
    h.load_source(MANIFEST, SCRIPT).unwrap();
    let loaded = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(loaded.len(), 1);

    // 扩展点熔断的事件在持着执行锁记录错误时发出：回调里取事件不互锁
    h.call_command("boom", &[]).unwrap_err();
    let tripped = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        matches!(
            tripped.as_slice(),
            [HostEvent::SiteTripped { plugin_id, site, .. }]
                if plugin_id == "p" && site.contains("boom")
        ),
        "实际: {tripped:?}"
    );
    // 装载事件已被取走：之后的回调只带新事件
    h.disable("p", "test").unwrap();
    let disabled = rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(disabled.as_slice(), [HostEvent::Disabled { .. }]));
}
