//! 宿主契约里的提交点校验：hook 事件的订阅权限、任务 payload 的 schema。
//! 两者都在脚本动作的入口统一执行，不管宿主怎么投递、runner 怎么写。

use std::sync::{Arc, Mutex};

use pluginkit::{
    BreakerConfig, HostDescriptor, PluginHost, PluginManifest, SandboxPolicy, TaskRunner,
};
use serde_json::{Value, json};

struct Echo(Mutex<Vec<Value>>);
impl TaskRunner for Echo {
    fn run(&self, _: &str, payload: &Value) -> Result<Value, Value> {
        self.0.lock().unwrap().push(payload.clone());
        Ok(json!({}))
    }
}

fn load(host: &PluginHost, id: &str, permissions: &str, script: &str) {
    host.load_source(
        &format!("id = \"{id}\"\nname = \"{id}\"\npermissions = [{permissions}]\n"),
        script,
    )
    .unwrap();
}

#[test]
fn hook_event_permission_gates_subscription() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.declare_hook_event("vip_only", pluginkit::HookScope::Broadcast);
    assert_eq!(h.hook_permission("vip_only"), None);
    h.set_hook_permission("vip_only", Some("vip"));
    let script = r#"
fn subscribe() { register_hook("vip_only", "on"); }
fn on(payload) { payload; }
"#;
    load(&h, "plain", "\"hooks\"", script);
    load(&h, "vip", "\"hooks\", \"vip\"", script);

    let err = h
        .call_plugin_fn("plain", "subscribe", &[])
        .unwrap_err()
        .to_string();
    assert!(
        err.contains(r#"hook 事件 "vip_only" 需要权限 "vip""#),
        "{err}"
    );
    assert!(h.hook_targets("vip_only").is_empty(), "没登记上");
    h.call_plugin_fn("vip", "subscribe", &[]).unwrap();
    assert_eq!(h.hook_targets("vip_only").len(), 1);

    // 清单申请了、宿主没授予：同样订阅不上
    load(&h, "denied", "\"hooks\", \"vip\"", script);
    h.set_plugin_grants("denied", Some(["hooks".to_string()].into()))
        .unwrap();
    let err = h
        .call_plugin_fn("denied", "subscribe", &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("没有授予"), "{err}");

    // 撤掉声明后谁都订得上的；重新登记范围也会撤掉订阅权限
    h.set_hook_permission("vip_only", None);
    h.call_plugin_fn("plain", "subscribe", &[]).unwrap();
    h.set_hook_permission("vip_only", Some("vip"));
    assert_eq!(h.hook_permission("vip_only").as_deref(), Some("vip"));
    h.declare_hook_event("vip_only", pluginkit::HookScope::Broadcast);
    assert_eq!(h.hook_permission("vip_only"), None);
    // 没登记过的事件声明权限时顺带登记为广播
    h.set_hook_permission("brand_new", Some("vip"));
    assert_eq!(
        h.hook_scope("brand_new"),
        Some(pluginkit::HookScope::Broadcast)
    );
}

#[test]
fn descriptor_declares_hook_permissions_and_task_payload_schemas() {
    let descriptor = HostDescriptor::parse(
        r#"
[[hook_events]]
name = "session_started"
permission = "vip"

[[hook_events]]
name = "plain_event"

[[tasks]]
kind = "echo"

[tasks.payload_schema]
type = "object"
required = ["url"]

[tasks.payload_schema.properties]
url = { type = "string" }
"#,
    )
    .unwrap();
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.install_host_descriptor(&descriptor);
    assert_eq!(h.hook_permission("session_started").as_deref(), Some("vip"));
    assert_eq!(h.hook_permission("plain_event"), None);
    assert_eq!(
        h.task_payload_schema("echo"),
        Some(json!({
        "type": "object",
        "required": ["url"],
            "properties": { "url": { "type": "string" } }
        }))
    );
    assert!(h.task_payload_schema("unknown").is_none());
}

#[test]
fn task_payload_is_checked_against_the_schema_before_the_runner_sees_it() {
    // 被拒的提交是运行错误，会计入熔断；这里连续拒绝多次，把阈值抬高
    let breaker = BreakerConfig {
        max_errors: 100,
        ..BreakerConfig::default()
    };
    let h = PluginHost::new(SandboxPolicy::default(), breaker);
    let seen = Arc::new(Echo(Mutex::new(Vec::new())));
    h.add_task_runner("echo", seen.clone() as Arc<dyn TaskRunner>);
    load(
        &h,
        "p",
        "\"tasks\"",
        r#"
fn missing() { task_run("echo", #{}); }
fn typed() { task_run("echo", #{ url: 1 }); }
fn extra() { task_run("echo", #{ url: "a", other: 1 }); }
fn not_object() { task_run("echo", "text"); }
fn fine() { task_run("echo", #{ url: "a" }, "tag"); }
"#,
    );
    // 没声明 schema 时什么都收
    h.call_plugin_fn("p", "missing", &[]).unwrap();
    wait_for(&seen, 1);

    h.set_task_payload_schema(
        "echo",
        Some(json!({
            "type": "object",
            "required": ["url"],
            "properties": { "url": { "type": "string" } },
            "additionalProperties": false
        })),
    )
    .unwrap();
    for (f, expected) in [
        ("missing", "payload 缺少必填项 url"),
        ("typed", "payload.url 应为 string，实际是 number"),
        ("not_object", "payload 应为 object，实际是 string"),
        ("extra", "payload.other 不在 schema 里"),
    ] {
        let err = h.call_plugin_fn("p", f, &[]).unwrap_err().to_string();
        assert!(err.contains(expected), "{f}: {err}");
    }
    assert_eq!(seen.0.lock().unwrap().len(), 1, "被拒的提交 runner 收不到");

    // 合规的提交：按脚本给的原样校验（additionalProperties 为 false 也过，
    // 因为注入的 plugin_id 不在脚本给的 payload 里），runner 收到的是带
    // plugin_id 的 payload
    h.call_plugin_fn("p", "fine", &[]).unwrap();
    wait_for(&seen, 2);
    assert_eq!(
        seen.0.lock().unwrap().as_slice(),
        [
            json!({ "plugin_id": "p" }),
            json!({ "url": "a", "plugin_id": "p" })
        ]
    );

    // 不支持的关键字登记不了，原 schema 保留；撤掉之后不再校验
    let err = h
        .set_task_payload_schema("echo", Some(json!({ "type": "object", "minLength": 3 })))
        .unwrap_err();
    assert!(
        err.contains(r#"任务类型 "echo" 的 payload_schema"#),
        "{err}"
    );
    assert!(h.call_plugin_fn("p", "missing", &[]).is_err());
    h.set_task_payload_schema("echo", None).unwrap();
    h.call_plugin_fn("p", "missing", &[]).unwrap();
    wait_for(&seen, 3);
}

/// runner 在后台线程上跑：等到它收到 `n` 个任务。
fn wait_for(seen: &Echo, n: usize) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while seen.0.lock().unwrap().len() < n {
        assert!(
            std::time::Instant::now() < deadline,
            "runner 没收到第 {n} 个任务"
        );
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

/// 插件清单声明了面向的宿主：装载和安装都按宿主描述文件的 id / 版本核对。
#[test]
fn plugin_declares_which_host_it_is_made_for() {
    use pluginkit::PluginError;
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let descriptor = HostDescriptor::parse("id = \"anyemu\"\nversion = \"0.4.2\"\n").unwrap();
    h.install_host_descriptor(&descriptor);
    let load = |id: &str, host: &str| {
        h.load_source_kdl(
            &format!("id \"{id}\"\nname \"x\"\n{host}\n"),
            "fn plugin_init() { (); }",
        )
    };

    // 没声明宿主的插件在任何宿主上都能装；相符的也照常
    load("anywhere", "").unwrap();
    load("mine", "host \"anyemu\"").unwrap();
    load("old", "host \"anyemu\"\nmin_host_version \"0.4.2\"").unwrap();

    let err = load("foreign", "host \"other-host\"").unwrap_err();
    assert!(
        matches!(
            &err,
            PluginError::HostMismatch { wanted, have } if wanted == "other-host" && have == "anyemu"
        ),
        "{err}"
    );
    assert_eq!(err.code(), "host_mismatch");
    let err = load("newer", "host \"anyemu\"\nmin_host_version \"0.5.0\"").unwrap_err();
    assert!(
        err.to_string()
            .contains("需要 anyemu >= 0.5.0，当前宿主 anyemu 0.4.2"),
        "{err}"
    );

    // 宿主没声明自己的 id / 版本：无从核对，只告警
    let bare = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    bare.install_host_descriptor(&HostDescriptor::default());
    let unverified = PluginManifest::parse_kdl(
        "id \"u\"\nname \"x\"\nhost \"anyemu\"\nmin_host_version \"9.0\"\n",
    )
    .unwrap();
    bare.check_plugin_host(&unverified).unwrap();
    bare.take_logs();
    assert!(
        bare.load_source_kdl(
            "id \"u\"\nname \"x\"\nhost \"anyemu\"\nmin_host_version \"9.0\"\n",
            "fn plugin_init() { (); }"
        )
        .is_ok()
    );
    let warnings: Vec<_> = bare
        .take_logs()
        .into_iter()
        .filter(|log| log.message.contains("无法核对"))
        .map(|log| log.message)
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
}

/// 安装和装载走同一道门：面向别的宿主的包装不上。
#[test]
fn install_refuses_a_plugin_made_for_another_host() {
    let tmp = tempfile::tempdir().unwrap();
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.install_host_descriptor(&HostDescriptor::parse("id = \"anyemu\"\n").unwrap());
    let zip = tmp.path().join("demo.zip");
    let mut writer = zip::ZipWriter::new(std::fs::File::create(&zip).unwrap());
    let options =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, body) in [
        (
            "plugin.kdl",
            "id \"demo\"\nname \"Demo\"\nhost \"other-host\"\n",
        ),
        ("main.rhai", "fn plugin_init() { (); }"),
    ] {
        writer.start_file(name, options).unwrap();
        std::io::Write::write_all(&mut writer, body.as_bytes()).unwrap();
    }
    writer.finish().unwrap();
    let root = tmp.path().join("plugins");
    let err = h
        .install_zip_with(
            &zip,
            &root,
            pluginkit::InstallOptions {
                load: false,
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(err.code(), "host_mismatch");
    assert!(!root.join("demo").exists());
    // 核对排在解压之前：连 staging 目录都没建
    assert!(!root.exists() || std::fs::read_dir(&root).unwrap().next().is_none());
}
