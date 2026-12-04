//! 宿主在加载插件之后才登记影响引擎形态的能力（界面回调、第一个宿主
//! 处理器、扩展点种类、文件沙箱）：已加载的插件重建引擎，登记照样生效。

use std::sync::{Arc, Mutex};
use std::time::Duration;

use pluginkit::registry::ExtensionKind;
use pluginkit::{BreakerConfig, PluginHost, PluginState, SandboxPolicy, UiDelegate};

const MANIFEST: &str =
    "id = \"p\"\nname = \"p\"\npermissions = [\"commands\", \"hooks\", \"ui\", \"files\"]\n";

const SCRIPT: &str = r#"
fn plugin_init() { (); }
fn use_handler() { host_call("ping", #{}); }
fn use_extension() { register_extension("tool", "t", "run", #{}); }
fn use_files() { file_list().len(); }
fn use_toast() { ui_toast("info", "hi"); }
fn run() { 1; }
"#;

#[derive(Default)]
struct RecordingUi(Mutex<Vec<String>>);
impl UiDelegate for RecordingUi {
    fn open_modal(&self, _: &str, _: &str) {}
    fn close_modal(&self, _: &str, _: &str) {}
    fn toast(&self, plugin_id: &str, level: &str, message: &str) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{plugin_id} {level} {message}"));
    }
}

fn loaded() -> PluginHost {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host
}

/// `plugin_init` 跑过的次数：重建引擎 = 重新初始化，它会再跑一次。
fn inits(host: &PluginHost, plugin: &str) -> u64 {
    host.call_stats(plugin).unwrap().functions["plugin_init"].calls
}

fn assert_rebuilt_once(host: &PluginHost) {
    assert_eq!(inits(host, "p"), 2);
    assert_eq!(host.plugin_state("p"), Some(PluginState::Active));
}

#[test]
fn first_host_handler_after_load_makes_host_call_available() {
    let h = loaded();
    let err = h
        .call_plugin_fn("p", "use_handler", &[])
        .unwrap_err()
        .to_string();
    assert!(err.contains("host_call"), "{err}");
    h.set_host_handler(
        "ping",
        "commands",
        Arc::new(|_: &str, _: &serde_json::Value| Ok(serde_json::Value::String("pong".into()))),
    );
    assert_rebuilt_once(&h);
    assert_eq!(
        h.call_plugin_fn("p", "use_handler", &[]).unwrap(),
        serde_json::json!("pong")
    );

    // 之后增删改处理器立即生效，不再重建
    h.set_host_handler(
        "echo",
        "commands",
        Arc::new(|_: &str, p: &serde_json::Value| Ok(p.clone())),
    );
    h.remove_host_handler("echo");
    assert_eq!(inits(&h, "p"), 2);
}

#[test]
fn first_extension_kind_after_load_makes_register_extension_available() {
    let h = loaded();
    assert!(h.call_plugin_fn("p", "use_extension", &[]).is_err());
    h.register_extension_kind("tool", "commands");
    assert_rebuilt_once(&h);
    assert_eq!(
        h.call_plugin_fn("p", "use_extension", &[]).unwrap(),
        serde_json::json!("t")
    );
    assert_eq!(h.extensions_of("tool")[0].fn_name, "run");

    // 第二个种类不用重建
    h.register_extension_kind_with(ExtensionKind {
        name: "other".into(),
        permissions: vec!["commands".into()],
        opts_schema: None,
        description: String::new(),
    })
    .unwrap();
    assert_eq!(inits(&h, "p"), 2);
}

#[test]
fn files_sandbox_after_load_only_rebuilds_plugins_that_ask_for_files() {
    let h = loaded();
    h.load_source(
        "id = \"nofiles\"\nname = \"nofiles\"\npermissions = [\"commands\"]\n",
        "fn plugin_init() { (); }",
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    h.set_files_root(Some(dir.path().to_path_buf()));
    assert_rebuilt_once(&h);
    assert_eq!(
        h.call_plugin_fn("p", "use_files", &[]).unwrap(),
        serde_json::json!(0)
    );
    // 没申请 files 的插件不受影响
    assert_eq!(inits(&h, "nofiles"), 1);
    // 根目录没变就不重建
    h.set_files_root(Some(dir.path().to_path_buf()));
    assert_eq!(inits(&h, "p"), 2);
}

#[test]
fn ui_delegate_after_load_makes_ui_functions_available() {
    let h = loaded();
    assert!(h.call_plugin_fn("p", "use_toast", &[]).is_err());
    let ui = Arc::new(RecordingUi::default());
    h.set_ui_delegate(Arc::clone(&ui) as Arc<dyn UiDelegate>);
    assert_rebuilt_once(&h);
    h.call_plugin_fn("p", "use_toast", &[]).unwrap();
    assert_eq!(ui.0.lock().unwrap().as_slice(), ["p info hi"]);
    // 换一个回调桥不用重建：插件读的是当前那一个
    let other = Arc::new(RecordingUi::default());
    h.set_ui_delegate(Arc::clone(&other) as Arc<dyn UiDelegate>);
    assert_eq!(inits(&h, "p"), 2);
    h.call_plugin_fn("p", "use_toast", &[]).unwrap();
    assert_eq!(other.0.lock().unwrap().as_slice(), ["p info hi"]);
}

#[test]
fn rebuild_keeps_a_disabled_plugin_disabled_and_resets_memory_state() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        "id = \"p\"\nname = \"p\"\npermissions = [\"commands\"]\n",
        r#"
let n = 0;
fn bump() { n += 1; n; }
fn plugin_init() { register_command("bump", "bump"); }
"#,
    )
    .unwrap();
    h.call_command("bump", &[]).unwrap();
    h.disable("p", "维护").unwrap();
    h.add_engine_hook(Arc::new(
        |_: &mut rhai::Engine, _: &pluginkit::EngineCtx<'_>| {},
    ));
    // 禁用的插件只换引擎，保持禁用；启用后重新初始化，内存状态从头开始
    assert_eq!(
        h.plugin_state("p"),
        Some(PluginState::Disabled {
            reason: "维护".into()
        })
    );
    h.enable("p").unwrap();
    assert_eq!(h.call_command("bump", &[]).unwrap(), serde_json::json!(1));
}

/// 重建时重新初始化失败：那个插件留在禁用态，别的插件照常。
#[test]
fn a_plugin_that_fails_to_reinitialize_stays_disabled() {
    let h = PluginHost::new(
        SandboxPolicy {
            call_timeout: Some(Duration::from_millis(30)),
            ..SandboxPolicy::default()
        },
        BreakerConfig::default(),
    );
    // 「上膛」记在 storage 里：重建会重跑顶层，内存里的标记会被冲掉
    h.load_source(
        "id = \"slow\"\nname = \"slow\"\npermissions = [\"commands\", \"storage\"]\n",
        r#"
fn arm() { storage_set("armed", true); }
fn plugin_init() { if storage_get_or("armed", false) { let x = 0; while true { x += 1; } } }
"#,
    )
    .unwrap();
    h.load_source(
        "id = \"ok\"\nname = \"ok\"\npermissions = [\"commands\"]\n",
        "fn plugin_init() { (); }",
    )
    .unwrap();
    h.call_plugin_fn("slow", "arm", &[]).unwrap();
    h.add_engine_hook(Arc::new(
        |_: &mut rhai::Engine, _: &pluginkit::EngineCtx<'_>| {},
    ));
    assert!(matches!(
        h.plugin_state("slow"),
        Some(PluginState::Disabled { .. })
    ));
    assert!(h.registry_snapshot().is_empty(), "失败插件的登记撤掉");
    assert_eq!(inits(&h, "ok"), 2);
}
