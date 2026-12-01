//! 清单的 KDL 写法（`plugin.kdl`）端到端：装载、签名、安装、打包，
//! 与 TOML 写法走同一条路。

use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use pluginkit::sign::{self, SIG_FILE, SignatureStatus};
use pluginkit::{BreakerConfig, PluginHost, PluginManifest, SandboxPolicy};

const TOML: &str = r#"id = "kdl-demo"
name = "KDL Demo"
version = "0.2.0"
api_version = 1
permissions = ["commands", "config"]

[[config]]
key = "columns"
type = "int"
default = 6
min = 1
max = 12
"#;

const KDL: &str = r#"// 字段与 plugin.toml 同名同义
id "kdl-demo"
name "KDL Demo"
version "0.2.0"
api_version 1
permissions "commands" "config"

config {
    key "columns"
    type "int"
    default 6
    min 1
    max 12
}
"#;

const SCRIPT: &str = r#"fn plugin_init() { register_command("hi", "say_hi"); config_set("columns", 3); }
fn say_hi() { "你好"; }
"#;

fn write_plugin(dir: &Path, manifest_file: &str, manifest: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join(manifest_file), manifest).unwrap();
    std::fs::write(dir.join("main.rhai"), SCRIPT).unwrap();
    dir.to_path_buf()
}

/// 把目录打成 zip（文件在包根）。
fn zip_dir(dir: &Path, out: &Path) -> PathBuf {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    let mut w = zip::ZipWriter::new(std::fs::File::create(out).unwrap());
    let opts = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    for name in names {
        w.start_file(name.clone(), opts).unwrap();
        w.write_all(&std::fs::read(dir.join(&name)).unwrap()).unwrap();
    }
    w.finish().unwrap();
    out.to_path_buf()
}

fn key_pair() -> ([u8; 32], String) {
    use rand_core::OsRng;
    let sk = ed25519_dalek::SigningKey::generate(&mut OsRng);
    (sk.to_bytes(), sign::to_hex(&sk.verifying_key().to_bytes()))
}

fn policy(require_signed: bool, trusted: &[String]) -> SandboxPolicy {
    SandboxPolicy {
        require_signed,
        trusted_signing_keys: trusted.to_vec(),
        ..SandboxPolicy::default()
    }
}

#[test]
fn kdl_and_toml_are_the_same_manifest() {
    assert_eq!(
        PluginManifest::parse_kdl(KDL).unwrap(),
        PluginManifest::parse(TOML).unwrap()
    );
}

#[test]
fn load_dir_reads_plugin_kdl() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = write_plugin(&tmp.path().join("kdl-demo"), "plugin.kdl", KDL);
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    assert_eq!(host.load_dir(&dir).unwrap(), "kdl-demo");
    assert_eq!(host.call_command("hi", &[]).unwrap(), serde_json::json!("你好"));
    // 脚本写进去的配置值与 TOML 写法读到的是同一份 schema
    assert_eq!(
        host.config_value_of("kdl-demo", "columns"),
        Some(serde_json::json!(3))
    );
}

#[test]
fn load_source_kdl_loads_a_manifest_from_memory() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    assert_eq!(host.load_source_kdl(KDL, SCRIPT).unwrap(), "kdl-demo");
    assert_eq!(
        host.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );
    // 内存里的清单字符串不猜写法：TOML 文本交给 load_source_kdl 是 KDL 语法错误
    let err = host.load_source_kdl(TOML, SCRIPT).unwrap_err().to_string();
    assert!(err.contains("plugin.kdl"), "{err}");
}

#[test]
fn a_directory_must_have_exactly_one_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let both = write_plugin(&tmp.path().join("both"), "plugin.kdl", KDL);
    std::fs::write(both.join("plugin.toml"), TOML).unwrap();
    let err = host.load_dir(&both).unwrap_err().to_string();
    assert!(err.contains("只能有一个"), "{err}");

    let none = tmp.path().join("none");
    std::fs::create_dir_all(&none).unwrap();
    std::fs::write(none.join("main.rhai"), SCRIPT).unwrap();
    assert!(host.load_dir(&none).is_err());
}

#[test]
fn signature_covers_plugin_kdl() {
    let tmp = tempfile::tempdir().unwrap();
    let (seed, pubkey) = key_pair();
    let dir = write_plugin(&tmp.path().join("kdl-demo"), "plugin.kdl", KDL);
    sign::sign_dir(&dir, &seed).unwrap();
    assert_eq!(
        sign::verify_dir(&dir, std::slice::from_ref(&pubkey)),
        SignatureStatus::Valid
    );

    let host = PluginHost::new(
        policy(true, std::slice::from_ref(&pubkey)),
        BreakerConfig::default(),
    );
    assert_eq!(host.load_dir(&dir).unwrap(), "kdl-demo");

    // 签发后改清单（哪怕只是改一个权限）：验签失败，拒绝加载
    let tampered = write_plugin(&tmp.path().join("tampered"), "plugin.kdl", KDL);
    std::fs::copy(dir.join(SIG_FILE), tampered.join(SIG_FILE)).unwrap();
    std::fs::write(tampered.join("plugin.kdl"), KDL.replace("\"config\"", "\"ui\"")).unwrap();
    assert_eq!(
        sign::verify_dir(&tampered, &[pubkey]),
        SignatureStatus::Invalid("签名与内容不符（plugin.toml / 入口 / 函数表在签发后被改动）".into())
    );
    assert!(host.load_dir(&tampered).is_err());
}

#[test]
fn install_zip_with_plugin_kdl_at_root_or_in_a_top_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let src = write_plugin(&tmp.path().join("src"), "plugin.kdl", KDL);
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let root = tmp.path().join("plugins");

    let id = host.install_zip(&zip_dir(&src, &tmp.path().join("a.zip")), &root).unwrap();
    assert_eq!(id, "kdl-demo");
    assert!(root.join("kdl-demo/plugin.kdl").is_file());
    assert!(!root.join("kdl-demo/plugin.toml").exists());
    assert_eq!(host.call_command("hi", &[]).unwrap(), serde_json::json!("你好"));

    // 包内带一层顶层目录的形态
    let wrapped = tmp.path().join("wrapped/kdl-demo");
    write_plugin(&wrapped, "plugin.kdl", KDL);
    let mut w = zip::ZipWriter::new(std::fs::File::create(tmp.path().join("b.zip")).unwrap());
    let opts = zip::write::SimpleFileOptions::default();
    for name in ["plugin.kdl", "main.rhai"] {
        w.start_file(format!("kdl-demo/{name}"), opts).unwrap();
        w.write_all(&std::fs::read(wrapped.join(name)).unwrap()).unwrap();
    }
    w.finish().unwrap();
    host.uninstall("kdl-demo", &root).unwrap();
    assert_eq!(
        host.install_zip(&tmp.path().join("b.zip"), &root).unwrap(),
        "kdl-demo"
    );

    // 两个清单都带的包：拒绝
    let both = write_plugin(&tmp.path().join("both"), "plugin.toml", TOML);
    std::fs::write(both.join("plugin.kdl"), KDL).unwrap();
    let err = host
        .install_zip(&zip_dir(&both, &tmp.path().join("c.zip")), &root)
        .unwrap_err()
        .to_string();
    assert!(err.contains("只能有一个"), "{err}");
}

#[test]
fn pack_from_a_kdl_manifest_ships_kdl_and_installs_signed() {
    let tmp = tempfile::tempdir().unwrap();
    let (seed, pubkey) = key_pair();
    let src = write_plugin(&tmp.path().join("src"), "plugin.kdl", KDL);
    let out_zip = tmp.path().join("kdl-demo.zip");
    let packed =
        pluginkit::pack::pack_grain_zip(&src, &out_zip, Some(&sign::to_hex(&seed))).unwrap();
    let names: Vec<&str> = packed.files.iter().map(|(n, _)| n.as_str()).collect();
    assert!(names.contains(&"plugin.kdl"), "{names:?}");
    assert!(!names.contains(&"plugin.toml"), "{names:?}");

    // 包里的清单是 KDL，注入了 grain 分发形态，配置项原样
    let mut archive = zip::ZipArchive::new(std::fs::File::open(&out_zip).unwrap()).unwrap();
    let mut manifest_src = String::new();
    archive
        .by_name("plugin.kdl")
        .unwrap()
        .read_to_string(&mut manifest_src)
        .unwrap();
    let manifest = PluginManifest::parse_kdl(&manifest_src).unwrap();
    assert_eq!(
        manifest.distribution,
        pluginkit::manifest::Distribution::Grain
    );
    assert_eq!(manifest.config[0].default, toml::Value::Integer(6));

    let host = PluginHost::new(policy(true, &[pubkey]), BreakerConfig::default());
    let root = tmp.path().join("plugins");
    assert_eq!(
        host.install_zip_signed(&out_zip, &root).unwrap(),
        "kdl-demo"
    );
    assert_eq!(
        host.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );
}
