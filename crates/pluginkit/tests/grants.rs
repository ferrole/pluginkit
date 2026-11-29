//! 授权集：引擎按「清单申请的权限 ∩ 宿主授予的权限」构建。

use std::collections::HashSet;
use std::sync::Arc;

use pluginkit::{
    BreakerConfig, PermissionDiff, PluginHost, PluginManifest, PluginState, SandboxPolicy,
    UiDelegate, permission_diff,
};
use serde_json::json;

const MANIFEST: &str = r#"
id = "demo"
name = "Demo"
permissions = ["commands", "storage", "ui"]
"#;

const SCRIPT: &str = r#"
fn plugin_init() {
    register_command("put", "do_put");
    register_command("toast", "do_toast");
}
fn do_put() { storage_set("k", 1); }
fn do_toast() { ui_toast("info", "hi"); }
"#;

struct NoopUi;
impl UiDelegate for NoopUi {
    fn open_modal(&self, _: &str, _: &str) {}
    fn toast(&self, _: &str, _: &str, _: &str) {}
    fn close_modal(&self, _: &str, _: &str) {}
}

fn host() -> PluginHost {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.set_ui_delegate(Arc::new(NoopUi));
    host
}

fn granted(perms: &[&str]) -> HashSet<String> {
    perms.iter().map(|p| p.to_string()).collect()
}

#[test]
fn without_grants_everything_requested_is_granted() {
    let host = host();
    host.load_source(MANIFEST, SCRIPT).unwrap();
    assert_eq!(host.plugin_grants("demo"), None);
    assert!(host.denied_permissions("demo").is_empty());
    host.call_command("put", &[]).unwrap();
    host.call_command("toast", &[]).unwrap();
}

/// 没授予的权限，对应的宿主函数不存在；报错指向「没授予」而不是
/// 「清单没申请」。
#[test]
fn denied_permission_removes_its_functions() {
    let host = host();
    host.set_plugin_grants("demo", Some(granted(&["commands"])))
        .unwrap();
    host.load_source(MANIFEST, SCRIPT).unwrap();
    assert_eq!(
        host.denied_permissions("demo"),
        ["storage", "ui"],
        "按名排序"
    );
    assert!(
        host.take_logs()
            .iter()
            .any(|log| log.message.contains(r#"["storage", "ui"]"#))
    );
    let err = host.call_command("put", &[]).unwrap_err().to_string();
    assert!(err.contains("storage_set"), "{err}");
    assert!(err.contains("没有把它授予本插件"), "{err}");
    assert!(!err.contains("申请"), "{err}");
    let err = host.call_command("toast", &[]).unwrap_err().to_string();
    assert!(err.contains("ui_toast"), "{err}");
    // 清单申请了但没授予的权限不算「未知权限」
    assert!(host
        .take_logs()
        .iter()
        .all(|log| !log.message.contains("未知权限")));
}

/// 已加载的插件：改授权集立即生效，不用宿主再调重载。
#[test]
fn changing_grants_restarts_loaded_plugin() {
    let host = host();
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host.call_command("put", &[]).unwrap();

    host.set_plugin_grants("demo", Some(granted(&["commands"])))
        .unwrap();
    assert!(matches!(host.plugin_state("demo"), Some(PluginState::Active)));
    assert_eq!(host.denied_permissions("demo"), ["storage", "ui"]);
    assert!(host.call_command("put", &[]).is_err(), "撤销后函数不存在");
    assert!(
        host.registry_snapshot().command("put").is_some(),
        "重新初始化后登记还在"
    );

    host.set_plugin_grants("demo", None).unwrap();
    assert!(host.denied_permissions("demo").is_empty());
    host.call_command("put", &[]).unwrap();
    assert_eq!(host.plugin_grants("demo"), None);
}

#[test]
fn restart_keeps_a_disabled_plugin_disabled() {
    let host = host();
    host.load_source(MANIFEST, SCRIPT).unwrap();
    host.disable("demo", "用户关掉的").unwrap();
    host.set_plugin_grants("demo", Some(granted(&["commands"])))
        .unwrap();
    match host.plugin_state("demo") {
        Some(PluginState::Disabled { reason }) => assert_eq!(reason, "用户关掉的"),
        other => panic!("禁用的插件重启后不该变活跃: {other:?}"),
    }
    // 重新启用时按新授权集初始化
    host.enable("demo").unwrap();
    assert!(host.call_command("put", &[]).is_err());
}

/// 按新授权集重新初始化失败（plugin_init 用到了被撤销的函数）：插件留在
/// 禁用态，这次登记的扩展点撤掉；恢复授权后要宿主再 enable。
#[test]
fn failed_restart_leaves_plugin_disabled() {
    let host = host();
    host.load_source(
        MANIFEST,
        r#"
fn plugin_init() {
    storage_set("init", true);
    register_command("noop", "do_noop");
}
fn do_noop() { 1; }
"#,
    )
    .unwrap();
    let err = host
        .set_plugin_grants("demo", Some(granted(&["commands"])))
        .unwrap_err();
    assert!(err.to_string().contains("plugin_init 失败"), "{err}");
    assert!(matches!(
        host.plugin_state("demo"),
        Some(PluginState::Disabled { .. })
    ));
    assert!(host.registry_snapshot().command("noop").is_none());

    host.set_plugin_grants("demo", None).unwrap();
    assert!(matches!(
        host.plugin_state("demo"),
        Some(PluginState::Disabled { .. })
    ));
    host.enable("demo").unwrap();
    assert_eq!(host.call_command("noop", &[]).unwrap(), json!(1));
}

#[test]
fn grants_for_unloaded_plugin_apply_at_next_load() {
    let host = host();
    host.set_plugin_grants("demo", Some(granted(&["storage"])))
        .unwrap();
    host.load_source(MANIFEST, "fn put() { storage_set(\"k\", 1); }")
        .unwrap();
    assert_eq!(host.denied_permissions("demo"), ["commands", "ui"]);
    host.call_plugin_fn("demo", "put", &[]).unwrap();
    assert_eq!(
        host.plugin_storage("demo"),
        [("k".to_string(), json!(1))]
    );
    // 清单没申请的权限（比如 net）不在被拒列表里
    assert!(!host.denied_permissions("demo").contains(&"net".to_string()));
}

#[test]
fn permission_diff_reports_what_an_upgrade_adds() {
    let old = PluginManifest::parse(
        "id = \"a\"\nname = \"a\"\npermissions = [\"storage\", \"ui\"]\nnet_urls = [\"https://a.com/*\"]\n",
    )
    .unwrap();
    let same = permission_diff(&old, &old);
    assert_eq!(
        same,
        PermissionDiff::default(),
        "同一份清单没有差异"
    );
    assert!(!same.is_expansion());
    let new = PluginManifest::parse(
        "id = \"a\"\nname = \"a\"\npermissions = [\"storage\", \"net\", \"ui\"]\nnet_urls = [\"https://a.com/*\", \"https://b.com/*\"]\n",
    )
    .unwrap();
    let diff = permission_diff(&old, &new);
    assert_eq!(diff.permissions_added, ["net"]);
    assert!(diff.permissions_removed.is_empty());
    assert_eq!(diff.net_urls_added, ["https://b.com/*"]);
    assert!(diff.is_expansion());

    let shrunk = permission_diff(&new, &old);
    assert!(shrunk.permissions_added.is_empty());
    assert_eq!(shrunk.permissions_removed, ["net"]);
    assert!(!shrunk.is_expansion());
}

/// 升级后新增的权限在授权集里默认是没授予的：宿主没更新授权集，插件
/// 也拿不到新权限。
#[test]
fn permissions_added_by_an_upgrade_stay_ungranted() {
    let host = host();
    host.set_plugin_grants("demo", Some(granted(&["commands", "storage"])))
        .unwrap();
    host.load_source(MANIFEST, SCRIPT).unwrap();
    assert_eq!(host.denied_permissions("demo"), ["ui"]);
}
