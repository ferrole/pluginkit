//! M6 安装流端到端：zip 校验 / 安装 / 覆盖安装 / 卸载。

use std::io::Write;

use pluginkit::{BreakerConfig, PluginError, PluginHost, SandboxPolicy};

/// 内存构造 zip（可选注入恶意条目）。
fn build_zip(entries: &[(&str, &str)]) -> Vec<u8> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut w = zip::ZipWriter::new(cursor);
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for (name, content) in entries {
        w.start_file(*name, opts).unwrap();
        w.write_all(content.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn write_zip(dir: &std::path::Path, entries: &[(&str, &str)]) -> std::path::PathBuf {
    let p = dir.join("bundle.zip");
    std::fs::write(&p, build_zip(entries)).unwrap();
    p
}

const OK_MANIFEST: &str = r#"id = "installed"
name = "已安装插件"
version = "0.1.0"
api_version = 1
permissions = ["commands"]
"#;

const OK_SCRIPT: &str = r#"fn plugin_init() { register_command("hi", "say_hi"); }
fn say_hi() { "你好"; }
"#;

fn host() -> PluginHost {
    PluginHost::new(SandboxPolicy::default(), BreakerConfig::default())
}

#[test]
fn install_zip_at_root_and_call_command() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let plugins_root = tmp.path().join("plugins");
    let zip_path = write_zip(
        tmp.path(),
        &[("plugin.toml", OK_MANIFEST), ("main.rhai", OK_SCRIPT)],
    );
    let id = h.install_zip(&zip_path, &plugins_root).unwrap();
    assert_eq!(id, "installed");
    // 已装载可调用
    assert_eq!(
        h.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );
    // staging 目录已消失，最终目录就位
    assert!(plugins_root.join("installed").join("main.rhai").exists());
    assert!(!plugins_root.read_dir().unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".staging-")
    }));
}

#[test]
fn install_zip_with_top_level_dir_layout() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let plugins_root = tmp.path().join("plugins");
    let zip_path = write_zip(
        tmp.path(),
        &[
            ("my-plugin/plugin.toml", OK_MANIFEST),
            ("my-plugin/main.rhai", OK_SCRIPT),
            ("my-plugin/assets/readme.txt", "hi"),
        ],
    );
    let id = h.install_zip(&zip_path, &plugins_root).unwrap();
    assert_eq!(id, "installed");
    assert!(plugins_root.join("installed/assets/readme.txt").exists());
}

#[test]
fn install_zip_bad_api_version_rejected() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let plugins_root = tmp.path().join("plugins");
    let zip_path = write_zip(
        tmp.path(),
        &[
            (
                "plugin.toml",
                r#"id = "bad"
name = "Bad"
version = "0.1.0"
api_version = 99
"#,
            ),
            ("main.rhai", OK_SCRIPT),
        ],
    );
    let err = h.install_zip(&zip_path, &plugins_root).unwrap_err();
    assert!(
        matches!(err, PluginError::ApiVersion { .. }),
        "实际: {err:?}"
    );
    // 目录未被创建
    assert!(!plugins_root.join("bad").exists());
}

#[test]
fn install_zip_zip_slip_rejected() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let plugins_root = tmp.path().join("plugins");
    let zip_path = write_zip(
        tmp.path(),
        &[
            ("plugin.toml", OK_MANIFEST),
            ("main.rhai", OK_SCRIPT),
            ("../escape.txt", "恶意内容"),
        ],
    );
    let err = h.install_zip(&zip_path, &plugins_root).unwrap_err();
    assert!(
        err.to_string().contains("非法路径组件") || err.to_string().contains("顶层目录"),
        "实际: {err:?}"
    );
    // 逃逸文件不存在
    assert!(!tmp.path().join("escape.txt").exists());
    assert!(!plugins_root.join("escape.txt").exists());
}

#[test]
fn install_zip_bad_script_rejected_no_leftover() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let plugins_root = tmp.path().join("plugins");
    let zip_path = write_zip(
        tmp.path(),
        &[
            ("plugin.toml", OK_MANIFEST),
            ("main.rhai", "fn broken { !!! }"),
        ],
    );
    let err = h.install_zip(&zip_path, &plugins_root).unwrap_err();
    assert!(matches!(err, PluginError::Compile(_)));
    assert!(!plugins_root.join("installed").exists());
    // staging 已清理
    assert!(!plugins_root.read_dir().unwrap().any(|e| {
        e.unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".staging-")
    }));
}

#[test]
fn reinstall_overwrites_and_uninstall_removes() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let plugins_root = tmp.path().join("plugins");
    let zip_path = write_zip(
        tmp.path(),
        &[("plugin.toml", OK_MANIFEST), ("main.rhai", OK_SCRIPT)],
    );
    h.install_zip(&zip_path, &plugins_root).unwrap();
    // 覆盖安装（同 id 再次安装）
    h.install_zip(&zip_path, &plugins_root).unwrap();
    assert_eq!(
        h.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );

    // 卸载：插件目录被删、命令消失
    h.uninstall("installed", &plugins_root).unwrap();
    assert!(!plugins_root.join("installed").exists());
    assert!(h.registry_snapshot().command("hi").is_none());
    assert!(h.plugin_state("installed").is_none());
    // 卸载后重装仍可用
    h.install_zip(&zip_path, &plugins_root).unwrap();
    assert_eq!(
        h.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );
}
