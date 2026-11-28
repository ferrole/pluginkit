//! 错误位置保留回归：rhai 的行/列信息必须在 PluginError 消息里可见，
//! 否则插件作者只能看到无定位的错误串（devtools P0-B，见
//! docs/plugin-system/prd/plugin-devtools.md）。

use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};

fn manifest(perms: &[&str]) -> String {
    format!(
        r#"id = "pos"
name = "Pos"
version = "0.1.0"
api_version = 1
permissions = [{}]
"#,
        perms
            .iter()
            .map(|p| format!("{p:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

#[test]
fn script_throw_keeps_line_number() {
    // throw 在入口脚本第 4 行（rhai 行号从 1 起，含空行）
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let script = r#"
fn plugin_init() { register_command("boom", "do_boom"); }
fn do_boom() { throw "炸了"; }
"#;
    h.load_source(&manifest(&["commands"]), script).unwrap();
    let err = h.call_command("boom", &[]).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("line 3"), "运行错误应带行号，实际: {msg}");
}

#[test]
fn compile_error_keeps_line_number() {
    // ParseError Display 自带位置：确认 Compile 消息里行号没被二次加工丢掉
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let script = r#"
fn plugin_init() { let x = ; }
"#;
    let err = h
        .load_source(&manifest(&[]), script)
        .expect_err("语法错误应编译失败");
    let msg = err.to_string();
    assert!(msg.contains("line 2"), "编译错误应带行号，实际: {msg}");
}

#[test]
fn host_fn_error_has_no_noise_position() {
    // 宿主函数报错（script_err）位置为 NONE：不应拼出 "(none)" 这类噪声
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let script = r#"
fn plugin_init() { register_command("bad_task", "do_bad_task"); }
fn do_bad_task() { task_run("nope", #{}); }
"#;
    h.load_source(&manifest(&["tasks", "commands"]), script)
        .unwrap();
    let err = h.call_command("bad_task", &[]).unwrap_err();
    let msg = err.to_string();
    assert!(
        !msg.contains("none"),
        "NONE 位置不应出现在错误串里，实际: {msg}"
    );
}
