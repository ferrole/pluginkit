//! 结构化日志（log_kv）与 toast 动作按钮（ui_toast_actions）的脚本侧回归
//! （roadmap §4.6）：三档 level / kv 非 map 拒绝 / 动作解析钳制 /
//! toast_action hook 回投契约。

use std::sync::{Arc, Mutex};

use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy, ToastAction, UiDelegate};

fn manifest(permissions: &str) -> String {
    format!(
        r#"id = "demo"
name = "Demo"
version = "0.1.0"
api_version = 1
permissions = [{permissions}]
"#
    )
}

/// 收集 toast_actions 调用的测试 delegate（default 方法不覆盖的仍为 no-op）。
#[derive(Default)]
struct CollectUi {
    toasts: Mutex<Vec<(String, String, Vec<ToastAction>)>>,
}

impl UiDelegate for CollectUi {
    fn open_modal(&self, _: &str, _: &str) {}
    fn toast(&self, _: &str, _: &str, _: &str) {}
    fn close_modal(&self, _: &str, _: &str) {}
    fn toast_actions(&self, plugin_id: &str, level: &str, _message: &str, actions: &[ToastAction]) {
        self.toasts.lock().unwrap().push((
            plugin_id.to_string(),
            level.to_string(),
            actions.to_vec(),
        ));
    }
}

#[test]
fn log_kv_accepts_three_levels_and_rejects_non_map() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        &manifest(r#""storage""#),
        r#"
fn info() { log_kv("info", "抓取完成", #{count: 12, source: "steam"}) }
fn ok_alias() { log_kv("ok", "别名档", #{a: 1}) }
fn warn() { log_kv("warn", "超时", #{ms: 5000}) }
fn error() { log_kv("error", "失败", #{code: 42}) }
fn bad_kv() { log_kv("info", "坏 kv", [1, 2]) }
fn bad_level() { log_kv("verbose", "未知档", #{}) }
"#,
    )
    .unwrap();
    h.take_logs(); // 丢弃加载期宿主日志，只看脚本 log_kv

    for f in ["info", "ok_alias", "warn", "error"] {
        h.call_plugin_fn("demo", f, &[]).unwrap();
    }
    let logs = h.take_logs();
    assert_eq!(logs.len(), 4);
    // kv 原样入环（object map），四条 message 齐全
    assert_eq!(logs[0].kv.as_ref().unwrap()["count"], 12);
    assert_eq!(logs[0].kv.as_ref().unwrap()["source"], "steam");
    assert_eq!(logs[1].message, "别名档"); // "ok" 视作 info
    assert_eq!(logs[2].level, pluginkit::LogLevel::Warn);
    assert_eq!(logs[3].level, pluginkit::LogLevel::Error);
    assert_eq!(logs[3].kv.as_ref().unwrap()["code"], 42);

    // kv 非 object map → 脚本错误
    let err = h.call_plugin_fn("demo", "bad_kv", &[]).unwrap_err();
    assert!(err.to_string().contains("object map"), "{err}");
    // 未知 level → 脚本错误（错误里列合法取值）
    let err = h.call_plugin_fn("demo", "bad_level", &[]).unwrap_err();
    assert!(err.to_string().contains("info"), "{err}");
    // 坏调用只报脚本错误（宿主 record_error 会留一条无 kv 的错误日志），
    // 不该产生带 kv 的结构化日志
    for log in h.take_logs() {
        assert!(log.kv.is_none(), "坏调用不应落结构化日志: {log:?}");
    }
}

#[test]
fn log_kv_is_absent_without_permission_changes_nothing() {
    // log_kv 常驻：无权限插件照常可用（与 log_info 同组）
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        &manifest(""),
        "fn record() { log_kv(\"warn\", \"无权限也能记\", #{}) }",
    )
    .unwrap();
    h.take_logs(); // 丢弃加载期宿主日志
    h.call_plugin_fn("demo", "record", &[]).unwrap();
    let logs = h.take_logs();
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0].kv, Some(serde_json::json!({})));
}

#[test]
fn ui_toast_actions_gates_parses_and_clamps() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let ui = Arc::new(CollectUi::default());
    h.set_ui_delegate(ui.clone());
    h.load_source(
        &manifest(r#""ui""#),
        r#"
fn ok() { ui_toast_actions("info", "同步完成", [#{label: "重试", id: "retry"}, #{label: "忽略", id: "ignore"}]) }
fn empty() { ui_toast_actions("info", "空", []) }
fn four() { ui_toast_actions("info", "四个", [#{label: "a", id: "1"}, #{label: "b", id: "2"}, #{label: "c", id: "3"}, #{label: "d", id: "4"}]) }
fn no_label() { ui_toast_actions("info", "缺 label", [#{id: "x"}]) }
fn empty_label() { ui_toast_actions("info", "空 label", [#{label: "", id: "x"}]) }
fn not_array() { ui_toast_actions("info", "非数组", #{label: "x", id: "y"}) }
"#,
    )
    .unwrap();

    h.call_plugin_fn("demo", "ok", &[]).unwrap();
    let got = ui.toasts.lock().unwrap();
    let (pid, level, actions) = got.last().unwrap();
    assert_eq!(pid, "demo");
    assert_eq!(level, "info");
    assert_eq!(
        actions,
        &vec![
            ToastAction {
                label: "重试".into(),
                id: "retry".into()
            },
            ToastAction {
                label: "忽略".into(),
                id: "ignore".into()
            }
        ]
    );
    drop(got);

    // 五类非法输入全部脚本错误，且不触达 delegate
    for f in ["empty", "four", "no_label", "empty_label", "not_array"] {
        let err = h.call_plugin_fn("demo", f, &[]).unwrap_err();
        assert!(!err.to_string().is_empty(), "{f} 应报错");
    }
    assert_eq!(ui.toasts.lock().unwrap().len(), 1);
}

#[test]
fn toast_action_hook_payload_roundtrip() {
    // 回投契约：宿主点击按钮 → call_hook_to(plugin_id, "toast_action", {plugin_id, id, label})
    // → 插件 register_hook("toast_action", …) 收到 map。同时验证
    // "toast_action" 已是默认已知事件（注册不告警）。
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source(
        &manifest(r#""hooks", "ui", "storage""#),
        r#"
fn plugin_init() { register_hook("toast_action", "on_toast_action"); }
fn on_toast_action(ev) { storage_set("last", `${ev.id}:${ev.label}:${ev.plugin_id}`); }
"#,
    )
    .unwrap();
    // register_hook 不该产生「未知事件」警告（加载期宿主日志只有「插件已加载」）
    for log in h.take_logs() {
        assert!(
            !log.message.contains("不在宿主已知事件列表"),
            "toast_action 应为已知事件: {}",
            log.message
        );
    }
    h.call_hook_to(
        "demo",
        "toast_action",
        serde_json::json!({ "plugin_id": "demo", "id": "retry", "label": "重试" }),
    );
    let rows = h.plugin_storage("demo");
    assert_eq!(rows[0].0, "last");
    assert_eq!(rows[0].1, "retry:重试:demo");
}
