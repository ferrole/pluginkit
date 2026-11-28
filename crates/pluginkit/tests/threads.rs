//! 多线程语义：`PluginHost` 可跨线程共享；插件间并行、插件内串行；任务从
//! 多线程提交、多线程泵；卸载与在途调用互不踩。

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use pluginkit::{BreakerConfig, PluginError, PluginHost, PluginState, SandboxPolicy, TaskRunner};
use serde_json::{Value, json};

fn assert_send_sync<T: Send + Sync>() {}

fn manifest(id: &str, permissions: &str) -> String {
    format!("id = \"{id}\"\nname = \"{id}\"\npermissions = [{permissions}]\n")
}

/// 宿主处理器 `sleep(ms)`：在调用线程上睡 `ms` 毫秒（处理器内联执行，
/// 睡眠期间该插件的执行锁被占着），进入时给 `entered` 计数。
fn sleep_handler(entered: &Arc<AtomicUsize>) -> pluginkit::HostHandlerFn {
    let entered = Arc::clone(entered);
    Arc::new(move |_pid: &str, payload: &Value| {
        entered.fetch_add(1, Ordering::SeqCst);
        let ms = payload["ms"].as_u64().unwrap_or(0);
        std::thread::sleep(Duration::from_millis(ms));
        Ok(json!(ms))
    })
}

/// `n` 个插件，各导出 `slow(ms)`：经 `sleep` 处理器在调用线程上睡 `ms`
/// 毫秒。第二个返回值记处理器被进入的次数。
fn sleep_host(n: usize) -> (Arc<PluginHost>, Arc<AtomicUsize>) {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let entered = Arc::new(AtomicUsize::new(0));
    host.set_host_handler("sleep", "slow", sleep_handler(&entered));
    for i in 0..n {
        host.load_source(
            &manifest(&format!("p{i}"), "\"slow\""),
            r#"fn slow(ms) { host_call("sleep", #{ ms: ms }) }"#,
        )
        .unwrap();
    }
    (Arc::new(host), entered)
}

type Call = std::thread::JoinHandle<Result<Value, PluginError>>;

/// 后台线程上对共享宿主调一个方法。
fn start<T: Send + 'static>(
    host: &Arc<PluginHost>,
    f: impl FnOnce(&PluginHost) -> T + Send + 'static,
) -> std::thread::JoinHandle<T> {
    let host = Arc::clone(host);
    std::thread::spawn(move || f(&host))
}

/// 等后台线程结束；5 秒没结束即判互锁（互相等锁的线程不会自己醒）。
fn finish<T>(handle: std::thread::JoinHandle<T>, what: &str) -> T {
    let deadline = Instant::now() + Duration::from_secs(5);
    while !handle.is_finished() {
        assert!(Instant::now() < deadline, "{what} 没有结束：疑似锁互锁");
        std::thread::sleep(Duration::from_millis(5));
    }
    handle.join().unwrap()
}

/// 后台线程上调 p0 的 `fn_name(ms)`，等它真正进了脚本（处理器已被进入）
/// 再返回。
fn start_in_flight_call(
    host: &Arc<PluginHost>,
    entered: &AtomicUsize,
    fn_name: &str,
    ms: u64,
) -> Call {
    let before = entered.load(Ordering::SeqCst);
    let fn_name = fn_name.to_string();
    let call = start(host, move |h| {
        h.call_plugin_fn("p0", &fn_name, &[json!(ms)])
    });
    while entered.load(Ordering::SeqCst) == before {
        std::thread::sleep(Duration::from_millis(1));
    }
    call
}

#[test]
fn host_is_send_sync_and_shared_across_threads() {
    assert_send_sync::<PluginHost>();
    let (host, _) = sleep_host(3);
    // 8 个线程经同一个 Arc 共享宿主，各调一轮全部插件
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let host = Arc::clone(&host);
            std::thread::spawn(move || {
                (0..3)
                    .map(|i| {
                        host.call_plugin_fn(&format!("p{i}"), "slow", &[json!(0)])
                            .unwrap()
                    })
                    .collect::<Vec<_>>()
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), vec![json!(0), json!(0), json!(0)]);
    }
    assert_eq!(host.plugin_ids(), ["p0", "p1", "p2"]);
    // 整个宿主搬到别的线程上建、装、调
    let moved = std::thread::spawn(|| sleep_host(1).0.call_plugin_fn("p0", "slow", &[json!(0)]))
        .join()
        .unwrap()
        .unwrap();
    assert_eq!(moved, json!(0));
}

#[test]
fn different_plugins_run_in_parallel() {
    const N: u64 = 4;
    const MS: u64 = 200;
    let (host, _) = sleep_host(N as usize);
    let barrier = Arc::new(Barrier::new(N as usize));
    let t0 = Instant::now();
    let threads: Vec<_> = (0..N)
        .map(|i| {
            let host = Arc::clone(&host);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                host.call_plugin_fn(&format!("p{i}"), "slow", &[json!(MS)])
                    .unwrap()
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), json!(MS));
    }
    let elapsed = t0.elapsed();
    // 串行至少 N × MS = 800ms；并行只有一次 MS 的量级
    assert!(
        elapsed < Duration::from_millis(500),
        "不同插件的调用被串行化了: {elapsed:?}"
    );
}

#[test]
fn calls_on_one_plugin_are_serialized() {
    let (host, _) = sleep_host(1);
    let barrier = Arc::new(Barrier::new(2));
    let t0 = Instant::now();
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let host = Arc::clone(&host);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                host.call_plugin_fn("p0", "slow", &[json!(100)]).unwrap()
            })
        })
        .collect();
    for t in threads {
        assert_eq!(t.join().unwrap(), json!(100));
    }
    // 每次 sleep(100ms) 至少 100ms：两次调用不重叠 ⇒ 总耗时 ≥ 200ms
    assert!(
        t0.elapsed() >= Duration::from_millis(200),
        "同插件的调用重叠了: {:?}",
        t0.elapsed()
    );
}

#[test]
fn concurrent_counter_increments_lose_no_updates() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    const PLUGINS: usize = 2;
    const THREADS: usize = 8;
    const ITERS: usize = 50;
    for i in 0..PLUGINS {
        // 读-改-写全程在该插件的执行锁里 ⇒ 同插件的计数不会丢更新
        host.load_source(
            &manifest(&format!("p{i}"), "\"storage\""),
            r#"
fn bump() {
    let n = storage_get_or("n", 0) + 1;
    storage_set("n", n);
    n;
}
"#,
        )
        .unwrap();
    }
    let host = Arc::new(host);
    let threads: Vec<_> = (0..THREADS)
        .map(|t| {
            let host = Arc::clone(&host);
            std::thread::spawn(move || {
                for j in 0..ITERS {
                    let plugin = format!("p{}", (t + j) % PLUGINS);
                    host.call_plugin_fn(&plugin, "bump", &[]).unwrap();
                }
            })
        })
        .collect();
    for t in threads {
        t.join().unwrap();
    }
    for i in 0..PLUGINS {
        let got = host.call_plugin_fn(&format!("p{i}"), "bump", &[]).unwrap();
        assert_eq!(got, json!(THREADS * ITERS / PLUGINS + 1), "p{i} 丢了更新");
    }
}

struct Echo;
impl TaskRunner for Echo {
    fn run(&self, _kind: &str, payload: &Value) -> Result<Value, Value> {
        std::thread::sleep(Duration::from_millis(2));
        Ok(json!({ "i": payload["i"] }))
    }
}

#[test]
fn tasks_submitted_and_pumped_from_many_threads_all_arrive() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.add_task_runner("echo", Arc::new(Echo));
    host.load_source(
        &manifest("demo", "\"commands\", \"tasks\", \"storage\""),
        r#"
fn plugin_init() { register_command("kick", "kick"); }
fn kick(n) { for i in 0..n { task_run("echo", #{ i: i }, "echo"); } }
fn on_task_done(res) { storage_set("done", storage_get_or("done", 0) + 1); }
fn done() { storage_get_or("done", 0); }
"#,
    )
    .unwrap();
    let host = Arc::new(host);
    const THREADS: usize = 4;
    const CALLS: usize = 20;
    const PER_CALL: usize = 5;
    let total = THREADS * CALLS * PER_CALL;

    // 两个泵线程并发回投（泵互斥 ⇒ 进度→完成的顺序不乱）
    let stop = Arc::new(AtomicBool::new(false));
    let pumps: Vec<_> = (0..2)
        .map(|_| {
            let host = Arc::clone(&host);
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                loop {
                    host.poll_tasks();
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                }
            })
        })
        .collect();
    let producers: Vec<_> = (0..THREADS)
        .map(|_| {
            let host = Arc::clone(&host);
            std::thread::spawn(move || {
                for _ in 0..CALLS {
                    host.call_command("kick", &[json!(PER_CALL)]).unwrap();
                }
            })
        })
        .collect();
    for t in producers {
        t.join().unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        host.poll_tasks();
        if host.call_plugin_fn("demo", "done", &[]).unwrap() == json!(total) {
            break;
        }
        assert!(Instant::now() < deadline, "任务没有全部回投");
        std::thread::sleep(Duration::from_millis(2));
    }
    stop.store(true, Ordering::Relaxed);
    for t in pumps {
        t.join().unwrap();
    }
}

#[test]
fn polling_while_a_call_trips_the_breaker_does_not_deadlock() {
    // 回调回投前的检查要读状态、再取执行锁；熔断则在持有执行锁时写状态。
    // 前者不能把状态锁带到执行锁上，否则泵与出错的那次调用互锁。
    let host = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 1,
            window: Duration::from_secs(60),
        },
    );
    host.add_task_runner("echo", Arc::new(Echo));
    let entered = Arc::new(AtomicUsize::new(0));
    host.set_host_handler("sleep", "slow", sleep_handler(&entered));
    host.load_source(
        &manifest("p0", "\"slow\", \"tasks\""),
        r#"
fn boom(ms) { host_call("sleep", #{ ms: ms }); throw "boom"; }
fn kick() { task_run("echo", #{}, "echo"); }
fn on_task_done(res) { 1; }
"#,
    )
    .unwrap();
    let host = Arc::new(host);
    // 已完成、尚未回投的任务：泵会走到回投前的检查
    host.call_plugin_fn("p0", "kick", &[]).unwrap();
    std::thread::sleep(Duration::from_millis(20));
    // 在途调用：200ms 后抛错，熔断在持有执行锁时写状态
    let call = start_in_flight_call(&host, &entered, "boom", 200);
    finish(start(&host, PluginHost::poll_tasks), "poll_tasks");
    assert!(call.join().unwrap().is_err());
    assert!(matches!(
        host.plugin_state("p0"),
        Some(PluginState::Disabled { .. })
    ));
}

#[test]
fn unload_lets_in_flight_call_finish_then_refuses_new_calls() {
    let (host, entered) = sleep_host(1);
    let call = start_in_flight_call(&host, &entered, "slow", 150);
    let t0 = Instant::now();
    host.unload("p0").unwrap();
    // 卸载等在途调用（150ms）结束才返回
    assert!(
        t0.elapsed() >= Duration::from_millis(100),
        "unload 没等在途调用: {:?}",
        t0.elapsed()
    );
    assert_eq!(call.join().unwrap().unwrap(), json!(150));
    assert!(matches!(
        host.call_plugin_fn("p0", "slow", &[json!(0)]),
        Err(PluginError::NotLoaded(_))
    ));
    assert!(host.plugin_ids().is_empty());
}

#[test]
fn metadata_queries_do_not_wait_for_in_flight_calls() {
    let (host, entered) = sleep_host(1);
    let call = start_in_flight_call(&host, &entered, "slow", 300);
    // 调用进行中：查 manifest / 状态不必排在它后面
    let t0 = Instant::now();
    assert_eq!(
        host.manifest_of("p0").map(|m| m.id.clone()),
        Some("p0".into())
    );
    assert_eq!(host.plugin_state("p0"), Some(PluginState::Active));
    assert!(
        t0.elapsed() < Duration::from_millis(100),
        "元数据查询被在途调用挡住了: {:?}",
        t0.elapsed()
    );
    assert_eq!(call.join().unwrap().unwrap(), json!(300));
}
