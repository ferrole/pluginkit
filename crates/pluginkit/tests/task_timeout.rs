//! 任务超时：到点没交回结果的任务结算为 `timeout` 失败，未回投名额
//! 立即释放，runner 之后交回的结果丢弃。

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use pluginkit::{
    BreakerConfig, HostDescriptor, PluginHost, SandboxPolicy, TaskCancel, TaskRunner,
};

const MANIFEST: &str =
    "id = \"p\"\nname = \"p\"\npermissions = [\"tasks\", \"storage\", \"hooks\"]\n";

const SCRIPT: &str = r#"
let done = 0;
fn plugin_init() { register_hook("on_task_done", "on_task_done"); }
let last = "";
fn on_task_done(r) {
    done += 1;
    if r.ok { last = "ok"; } else { last = r.error.code; }
}
fn startTask(kind) { task_run(kind, #{}, "tagged"); }
fn pending() { task_pending(); }
fn doneCount() { done; }
fn lastCode() { last; }
fn startAndCancel(kind) { let id = task_run(kind, #{}); task_cancel(id); }
"#;

/// 睡 `ms` 毫秒再成功；`cooperative` 时每 5ms 看一次取消令牌，置位就
/// 提前退出并记下用时。
struct Runner {
    ms: u64,
    cooperative: bool,
    stopped_after_ms: Mutex<Option<u64>>,
}

impl Runner {
    fn new(ms: u64, cooperative: bool) -> Arc<Self> {
        Arc::new(Self {
            ms,
            cooperative,
            stopped_after_ms: Mutex::new(None),
        })
    }
}

impl TaskRunner for Runner {
    fn run(&self, _: &str, _: &serde_json::Value) -> Result<serde_json::Value, serde_json::Value> {
        Ok(serde_json::json!("late"))
    }

    fn run_with_cancel(
        &self,
        _: &str,
        _: &serde_json::Value,
        _: &dyn Fn(f64, String),
        cancel: &TaskCancel,
    ) -> Result<serde_json::Value, serde_json::Value> {
        let start = Instant::now();
        while start.elapsed() < Duration::from_millis(self.ms) {
            if self.cooperative && cancel.is_cancelled() {
                *self.stopped_after_ms.lock().unwrap() = Some(start.elapsed().as_millis() as u64);
                return Err("cancelled".into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(serde_json::json!("late"))
    }

    fn supports(&self, kind: &str) -> bool {
        kind == "slow"
    }
}

fn host(timeout: Option<Duration>) -> PluginHost {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.add_task_runner("slow", Runner::new(400, false));
    host.set_task_timeout("slow", timeout);
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host
}

/// 调插件的零参或单参函数；`arg` 为空串时不传参。
fn call(host: &PluginHost, f: &str, arg: &str) -> serde_json::Value {
    let args = if arg.is_empty() { Vec::new() } else { vec![serde_json::json!(arg)] };
    host.call_plugin_fn("p", f, &args).unwrap()
}

/// 反复泵，直到拿到结果或超时；返回这段时间拿到的全部结果。
fn pump(host: &PluginHost, wait: Duration) -> Vec<pluginkit::TaskOutcome> {
    let deadline = Instant::now() + wait;
    loop {
        let outcomes = host.poll_tasks();
        if !outcomes.is_empty() || Instant::now() >= deadline {
            return outcomes;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn timed_out_task_reports_timeout_and_frees_the_slot() {
    let host = host(Some(Duration::from_millis(40)));
    call(&host, "startTask", "slow");
    assert_eq!(call(&host, "pending", ""), 1);

    let outcomes = pump(&host, Duration::from_millis(500));
    assert_eq!(outcomes.len(), 1, "超时的任务恰好回投一次");
    let outcome = &outcomes[0];
    assert!(!outcome.ok);
    assert_eq!(outcome.kind, "slow");
    assert_eq!(outcome.tag, "tagged");
    assert_eq!(outcome.value["code"], "timeout");
    assert!(outcome.value["message"]
        .as_str()
        .unwrap()
        .contains("超过 40 毫秒"));
    assert_eq!(call(&host, "pending", ""), 0, "超时后未回投名额立即释放");
    assert_eq!(call(&host, "doneCount", ""), 1);
    assert_eq!(call(&host, "lastCode", ""), "timeout");

    // runner 400ms 后才交回的结果被丢弃，不再回投
    std::thread::sleep(Duration::from_millis(500));
    assert!(pump(&host, Duration::from_millis(50)).is_empty());
    assert_eq!(call(&host, "doneCount", ""), 1);
}

#[test]
fn cooperative_runner_stops_early() {
    let host = host(Some(Duration::from_millis(40)));
    let runner = Runner::new(10_000, true);
    host.add_task_runner("slow", Arc::clone(&runner) as Arc<dyn TaskRunner>);
    call(&host, "startTask", "slow");
    let outcomes = pump(&host, Duration::from_millis(500));
    assert_eq!(outcomes[0].value["code"], "timeout");
    // runner 每 5ms 看一次令牌，给它一点时间注意到
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        if runner.stopped_after_ms.lock().unwrap().is_some() || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    let stopped = runner.stopped_after_ms.lock().unwrap().unwrap_or(u64::MAX);
    assert!(stopped < 500, "取消令牌置位后 runner 应提前收工，实际 {stopped}ms");
}

#[test]
fn task_finishing_in_time_is_untouched() {
    let host = host(Some(Duration::from_millis(2_000)));
    call(&host, "startTask", "slow");
    let outcomes = pump(&host, Duration::from_millis(2_000));
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].ok);
    assert_eq!(call(&host, "lastCode", ""), "ok");
}

#[test]
fn user_cancel_is_not_reported_as_timeout() {
    let host = host(Some(Duration::from_millis(40)));
    call(&host, "startAndCancel", "slow");
    assert!(pump(&host, Duration::from_millis(300)).is_empty());
    assert_eq!(call(&host, "doneCount", ""), 0);
}

#[test]
fn no_timeout_unless_the_host_sets_one() {
    let host = host(None);
    call(&host, "startTask", "slow");
    assert!(pump(&host, Duration::from_millis(100)).is_empty(), "没到时间不回投");
    let outcomes = pump(&host, Duration::from_millis(2_000));
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].ok);
}

#[test]
fn descriptor_timeout_applies_and_zero_means_unlimited() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.add_task_runner("slow", Runner::new(400, false));
    host.add_task_runner("free", Runner::new(120, false));
    host.install_host_descriptor(
        &HostDescriptor::parse(
            "[[tasks]]\nkind = \"slow\"\ntimeout_ms = 40\n\n\
             [[tasks]]\nkind = \"free\"\ntimeout_ms = 0\n",
        )
        .unwrap(),
    );
    host.load_source(MANIFEST, SCRIPT).unwrap();

    call(&host, "startTask", "slow");
    let outcomes = pump(&host, Duration::from_millis(500));
    assert_eq!(outcomes[0].value["code"], "timeout");

    call(&host, "startTask", "free");
    let outcomes = pump(&host, Duration::from_millis(2_000));
    assert_eq!(outcomes.len(), 1);
    assert!(outcomes[0].ok, "timeout_ms = 0 表示不限");
}
