//! API 面快照测试：宿主函数按权限分组、门控确实生效。
//!
//! 这是插件作者文档（docs/plugin-system/design/api.md）的防漂移锚：
//! 能力表改动会先在这里炸，再同步文档。api_surface 的实现见
//! `host_api::api_surface`（rhai metadata feature 枚举引擎实际注册的签名）。

use pluginkit::api_surface;
use pluginkit::policy::SandboxPolicy;

#[test]
fn commands_group() {
    let s = api_surface(&SandboxPolicy::default());
    let cmds = &s["commands"];
    assert!(cmds.iter().any(|f| f.starts_with("register_command(")));
    // 其他注册类函数不得混入
    assert!(!cmds.iter().any(|f| f.starts_with("register_panel(")));
}

#[test]
fn storage_group_has_full_crud() {
    let s = api_surface(&SandboxPolicy::default());
    let st = &s["storage"];
    for name in [
        "storage_set",
        "storage_get",
        "storage_delete",
        "storage_keys",
        "storage_clear",
    ] {
        assert!(
            st.iter().any(|f| f.starts_with(&format!("{name}("))),
            "storage 组缺 {name}"
        );
    }
}

#[test]
fn tasks_group_has_run_and_cancel() {
    let s = api_surface(&SandboxPolicy::default());
    // arity-2 与 arity-3（tag）两个重载都在
    let runs: Vec<_> = s["tasks"]
        .iter()
        .filter(|f| f.starts_with("task_run("))
        .collect();
    assert!(
        runs.len() >= 2,
        "task_run 应有 arity-2/arity-3 两个重载: {runs:?}"
    );
    assert!(s["tasks"].iter().any(|f| f.starts_with("task_pending(")));
    assert!(s["tasks"].iter().any(|f| f.starts_with("task_cancel(")));
}

#[test]
fn storage_group_has_get_or() {
    let s = api_surface(&SandboxPolicy::default());
    assert!(
        s["storage"]
            .iter()
            .any(|f| f.starts_with("storage_get_or("))
    );
}

#[test]
fn chrome_group_has_game_chrome_overloads() {
    let s = api_surface(&SandboxPolicy::default());
    // arity-2 与 arity-3（可选 prefs_fn）两个重载都在 chrome 组
    let regs: Vec<_> = s["chrome"]
        .iter()
        .filter(|f| f.starts_with("register_game_chrome("))
        .collect();
    assert!(
        regs.len() >= 2,
        "register_game_chrome 应有 arity-2/arity-3 两个重载: {regs:?}"
    );
    // 其他注册类函数不得混入
    assert!(!s["chrome"].iter().any(|f| f.starts_with("register_page(")));
}

#[test]
fn ui_group_has_refresh() {
    let s = api_surface(&SandboxPolicy::default());
    assert!(s["ui"].iter().any(|f| f.starts_with("ui_refresh(")));
    // toast 动作按钮（roadmap §4.6）：ui_toast_actions 在 ui 组
    assert!(s["ui"].iter().any(|f| f.starts_with("ui_toast_actions(")));
}

#[test]
fn library_group_has_library_view_registration() {
    // P2 库视图提供者：登记在 library 名下（双权限门 library+ui，
    // permission_for_fn 单权限反查取首个命中，故 api_surface 归 library 组）。
    let s = api_surface(&SandboxPolicy::default());
    assert!(
        s["library"]
            .iter()
            .any(|f| f.starts_with("register_library_view(")),
        "library 组缺 register_library_view: {:?}",
        s.get("library")
    );
    // ui 组不含（双门函数只归首个命中权限组，避免文档双列）
    assert!(
        !s["ui"]
            .iter()
            .any(|f| f.starts_with("register_library_view(")),
        "register_library_view 不应重复出现在 ui 组"
    );
}

#[test]
fn always_group_has_core_and_stdlib() {
    let s = api_surface(&SandboxPolicy::default());
    let al = &s["always"];
    for name in [
        "log_info",
        // 结构化日志（roadmap §4.6）：常驻，kv 必须是 object map
        "log_kv",
        "json_parse",
        "json_stringify",
        "host_call",
        "trim",
        "crc32",
        "last_index_of",
        "filename",
        // P0 新增常驻函数
        "err_code",
        "is_nil",
        "json_get",
        "re_match",
        "re_find",
        "re_replace",
        "re_split",
        // 宿主自定义扩展点登记（函数常驻，权限按种类在调用点查）
        "register_extension",
    ] {
        assert!(
            al.iter().any(|f| f.starts_with(&format!("{name}("))),
            "always 组缺 {name}"
        );
    }
    // 门控函数不得混进 always
    for gated in [
        "register_command",
        "storage_set",
        "task_run",
        "ui_toast",
        "ui_refresh",
    ] {
        assert!(
            !al.iter().any(|f| f.starts_with(&format!("{gated}("))),
            "always 组不应含门控函数 {gated}"
        );
    }
}

#[test]
fn config_group_has_full_surface() {
    let s = api_surface(&SandboxPolicy::default());
    for name in ["config_get", "config_set", "config_all", "config_reset"] {
        assert!(
            s["config"]
                .iter()
                .any(|f| f.starts_with(&format!("{name}("))),
            "config 组缺 {name}"
        );
    }
}

#[test]
fn always_group_has_register_extension_overloads() {
    let s = api_surface(&SandboxPolicy::default());
    // arity-3（匿名）与 arity-4（带 id）两个重载都在
    let regs: Vec<_> = s["always"]
        .iter()
        .filter(|f| f.starts_with("register_extension("))
        .collect();
    assert!(
        regs.len() >= 2,
        "register_extension 应有 arity-3/arity-4 两个重载: {regs:?}"
    );
}

#[test]
fn every_capability_group_present() {
    let s = api_surface(&SandboxPolicy::default());
    for cap in pluginkit::capabilities::CAPABILITIES {
        // 任务类型权限（如 "net"）不注册函数、只在 task_run 提交点做
        // kind 门控，没有函数组可校验。
        if cap.functions.is_empty() {
            continue;
        }
        let group = s
            .get(cap.permission)
            .unwrap_or_else(|| panic!("权限组 {} 缺失（能力表与注册代码不同步）", cap.permission));
        for f in cap.functions {
            assert!(
                group.iter().any(|sig| sig.starts_with(&format!("{f}("))),
                "权限组 {} 缺函数 {f}（能力表登记了但没注册）",
                cap.permission
            );
        }
    }
}
