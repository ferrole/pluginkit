//! 签名护栏端到端：强制验签安装（`install_zip_signed`）、`require_signed`
//! 下的加载 / 重载路径、签名文件格式。全部用测试密钥，不碰任何生产密钥。

use std::io::Write as _;
use std::path::{Path, PathBuf};

use pluginkit::sign::{self, SIG_FILE, SignatureStatus};
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};

const MANIFEST: &str = r#"id = "signed-demo"
name = "Signed Demo"
version = "0.1.0"
api_version = 1
permissions = ["commands"]
"#;

const SCRIPT: &str = r#"fn plugin_init() { register_command("hi", "say_hi"); }
fn say_hi() { "你好"; }
"#;

fn key_pair() -> ([u8; 32], String) {
    let mut csprng = getrandom::rand_core::UnwrapErr(getrandom::SysRng);
    let sk = ed25519_dalek::SigningKey::generate(&mut csprng);
    (sk.to_bytes(), sign::to_hex(&sk.verifying_key().to_bytes()))
}

fn policy(require_signed: bool, trusted: &[String]) -> SandboxPolicy {
    SandboxPolicy {
        require_signed,
        trusted_signing_keys: trusted.to_vec(),
        ..SandboxPolicy::default()
    }
}

/// 落一个插件目录（manifest + 入口脚本）。
fn write_plugin(dir: &Path, manifest: &str, script: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("plugin.toml"), manifest).unwrap();
    std::fs::write(dir.join("main.rhai"), script).unwrap();
    dir.to_path_buf()
}

/// 把目录打成 zip（manifest 在包根）；调用方可在签名之后、打包之前
/// 改写目录里的文件来模拟篡改。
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
        w.write_all(&std::fs::read(dir.join(&name)).unwrap())
            .unwrap();
    }
    w.finish().unwrap();
    out.to_path_buf()
}

/// 已签名插件目录 + 对应 zip（测试的基本工件）。
fn signed_plugin(tmp: &Path, seed: &[u8; 32]) -> (PathBuf, PathBuf) {
    let src = write_plugin(&tmp.join("src"), MANIFEST, SCRIPT);
    sign::sign_dir(&src, seed).unwrap();
    let zip = zip_dir(&src, &tmp.join("signed.zip"));
    (src, zip)
}

/// plugins_root 下不得残留 staging / 旧版暂存目录。
fn assert_no_leftovers(plugins_root: &Path) {
    let Ok(entries) = std::fs::read_dir(plugins_root) else {
        return;
    };
    for e in entries.flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        assert!(
            !name.starts_with(".staging-") && !name.starts_with(".old-"),
            "残留临时目录: {name}"
        );
    }
}

#[test]
fn sig_file_carries_signature_and_signer_key() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let src = write_plugin(tmp.path(), MANIFEST, SCRIPT);
    assert_eq!(sign::sign_dir(&src, &seed).unwrap(), pubkey);

    let text = std::fs::read_to_string(src.join(SIG_FILE)).unwrap();
    let tokens: Vec<&str> = text.split_whitespace().collect();
    assert_eq!(
        tokens.len(),
        2,
        "签名文件应为「签名 + 签发公钥」两段: {text:?}"
    );
    assert_eq!(sign::parse_hex(tokens[0]).unwrap().len(), 64);
    assert_eq!(tokens[1], pubkey);
}

#[test]
fn signature_status_tells_missing_valid_untrusted_and_invalid_apart() {
    let (seed, pubkey) = key_pair();
    let (other_seed, other_pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let host = PluginHost::new(
        policy(false, std::slice::from_ref(&pubkey)),
        BreakerConfig::default(),
    );

    let unsigned = write_plugin(&tmp.path().join("unsigned"), MANIFEST, SCRIPT);
    assert_eq!(host.signature_status(&unsigned), SignatureStatus::Missing);

    let signed = write_plugin(&tmp.path().join("signed"), MANIFEST, SCRIPT);
    sign::sign_dir(&signed, &seed).unwrap();
    assert_eq!(host.signature_status(&signed), SignatureStatus::Valid);

    let foreign = write_plugin(&tmp.path().join("foreign"), MANIFEST, SCRIPT);
    sign::sign_dir(&foreign, &other_seed).unwrap();
    assert_eq!(
        host.signature_status(&foreign),
        SignatureStatus::Untrusted {
            signer: other_pubkey
        }
    );

    let tampered = write_plugin(&tmp.path().join("tampered"), MANIFEST, SCRIPT);
    sign::sign_dir(&tampered, &seed).unwrap();
    std::fs::write(tampered.join("main.rhai"), format!("{SCRIPT}\n// 被改动\n")).unwrap();
    assert!(matches!(
        host.signature_status(&tampered),
        SignatureStatus::Invalid(_)
    ));

    let garbage = write_plugin(&tmp.path().join("garbage"), MANIFEST, SCRIPT);
    std::fs::write(garbage.join(SIG_FILE), "not hex at all").unwrap();
    assert!(matches!(
        host.signature_status(&garbage),
        SignatureStatus::Invalid(_)
    ));
}

#[test]
fn signed_zip_installs_even_when_require_signed_is_off() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let (_, zip) = signed_plugin(tmp.path(), &seed);
    let plugins_root = tmp.path().join("plugins");

    // 策略没开 require_signed（宿主的「本地开发目录免签」形态）——
    // 安装包入口照样验签，签名有效 → 落盘并装载。
    let host = PluginHost::new(policy(false, &[pubkey]), BreakerConfig::default());
    let id = host.install_zip_signed(&zip, &plugins_root).unwrap();
    assert_eq!(id, "signed-demo");
    assert_eq!(
        host.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );
    assert!(plugins_root.join("signed-demo").join(SIG_FILE).is_file());
    assert_no_leftovers(&plugins_root);
}

#[test]
fn unsigned_zip_rejected_regardless_of_require_signed() {
    let (_, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let src = write_plugin(&tmp.path().join("src"), MANIFEST, SCRIPT);
    let zip = zip_dir(&src, &tmp.path().join("unsigned.zip"));

    for require_signed in [false, true] {
        let plugins_root = tmp.path().join(format!("plugins-{require_signed}"));
        let host = PluginHost::new(
            policy(require_signed, std::slice::from_ref(&pubkey)),
            BreakerConfig::default(),
        );
        let err = host
            .install_zip_signed(&zip, &plugins_root)
            .expect_err("未签名包必须被拒");
        assert_eq!(
            err.signature_status(),
            Some(&SignatureStatus::Missing),
            "拒绝原因须可判别: {err}"
        );
        // 不落盘、不留 staging、什么都不装载
        assert!(!plugins_root.join("signed-demo").exists());
        assert_no_leftovers(&plugins_root);
        assert!(host.plugin_ids().is_empty());
    }
}

#[test]
fn tampered_manifest_or_entry_rejected_and_old_install_survives() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let plugins_root = tmp.path().join("plugins");
    let host = PluginHost::new(policy(false, &[pubkey]), BreakerConfig::default());

    // 先装好一个签名有效的版本
    let (_, good_zip) = signed_plugin(&tmp.path().join("good"), &seed);
    host.install_zip_signed(&good_zip, &plugins_root).unwrap();

    for (label, tamper) in [
        ("plugin.toml", |dir: &Path| {
            std::fs::write(
                dir.join("plugin.toml"),
                MANIFEST.replace("version = \"0.1.0\"", "version = \"9.9.9\""),
            )
            .unwrap();
        }),
        ("main.rhai", |dir: &Path| {
            std::fs::write(
                dir.join("main.rhai"),
                format!("{SCRIPT}\nfn evil() {{ 1; }}"),
            )
            .unwrap();
        }),
    ] as [(&str, fn(&Path)); 2]
    {
        let work = tmp.path().join(format!("tampered-{label}"));
        let (dir, _) = signed_plugin(&work, &seed);
        tamper(&dir);
        // 签名之后才改动 → 包里的签名盖的还是改动前的内容
        let zip = zip_dir(&dir, &work.join("tampered.zip"));
        let err = host
            .install_zip_signed(&zip, &plugins_root)
            .expect_err("被改动的包必须被拒");
        assert!(
            matches!(err.signature_status(), Some(SignatureStatus::Invalid(_))),
            "{label}: {err}"
        );
        assert!(
            matches!(err, pluginkit::PluginError::At { ref path, .. } if path == &zip),
            "外层应带 zip 路径: {err}"
        );
        // 旧版本原样在跑
        assert_eq!(
            host.call_command("hi", &[]).unwrap(),
            serde_json::json!("你好")
        );
        assert_eq!(
            std::fs::read_to_string(plugins_root.join("signed-demo").join("plugin.toml")).unwrap(),
            MANIFEST,
            "落盘的应仍是签名有效的旧版"
        );
        assert_no_leftovers(&plugins_root);
    }
}

#[test]
fn zip_signed_by_untrusted_key_rejected_as_untrusted() {
    let (seed, signer) = key_pair();
    let (_, trusted) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let (_, zip) = signed_plugin(tmp.path(), &seed);

    let host = PluginHost::new(policy(false, &[trusted]), BreakerConfig::default());
    let err = host
        .install_zip_signed(&zip, &tmp.path().join("plugins"))
        .expect_err("非可信签发者的包必须被拒");
    assert_eq!(
        err.signature_status(),
        Some(&SignatureStatus::Untrusted { signer }),
        "{err}"
    );
}

#[test]
fn legacy_sig_without_signer_key_still_verifies() {
    // v1 旧格式：plugin.sig 只有签名、不带签发公钥——逐个可信公钥试。
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let src = write_plugin(&tmp.path().join("src"), MANIFEST, SCRIPT);
    let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
    let sig = ed25519_dalek::Signer::sign(&sk, &sign::signing_payload(&src).unwrap());
    std::fs::write(src.join(SIG_FILE), sign::to_hex(&sig.to_bytes())).unwrap();
    let zip = zip_dir(&src, &tmp.path().join("legacy.zip"));

    let host = PluginHost::new(policy(false, &[pubkey]), BreakerConfig::default());
    let id = host
        .install_zip_signed(&zip, &tmp.path().join("plugins"))
        .unwrap();
    assert_eq!(id, "signed-demo");

    // 旧格式验不过时归 Invalid（分不清是被改动还是别人签的）
    let (_, other) = key_pair();
    let stranger = PluginHost::new(policy(false, &[other]), BreakerConfig::default());
    assert!(matches!(
        stranger.signature_status(&src),
        SignatureStatus::Invalid(_)
    ));
}

#[test]
fn install_zip_under_require_signed_rejects_before_landing() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let host = PluginHost::new(policy(true, &[pubkey]), BreakerConfig::default());

    // 普通 install_zip：策略开启时同样在 staging 验签，未签名包不落盘
    let unsigned = write_plugin(&tmp.path().join("unsigned"), MANIFEST, SCRIPT);
    let unsigned_zip = zip_dir(&unsigned, &tmp.path().join("unsigned.zip"));
    let root = tmp.path().join("plugins");
    let err = host
        .install_zip(&unsigned_zip, &root)
        .expect_err("require_signed 下未签名包必须被拒");
    assert_eq!(err.signature_status(), Some(&SignatureStatus::Missing));
    assert!(!root.join("signed-demo").exists());
    assert_no_leftovers(&root);

    // 已签名包照常可装
    let (_, zip) = signed_plugin(&tmp.path().join("good"), &seed);
    let id = host.install_zip(&zip, &root).unwrap();
    assert_eq!(id, "signed-demo");
}

#[test]
fn reload_from_dir_rejects_tampered_plugin_and_keeps_old_version() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let (src, _) = signed_plugin(tmp.path(), &seed);
    let host = PluginHost::new(policy(true, &[pubkey]), BreakerConfig::default());
    host.load_dir(&src).unwrap();

    // 加载后改动一行脚本（文件监听触发的热重载场景）→ 签名失效
    std::fs::write(
        src.join("main.rhai"),
        format!("{SCRIPT}\nfn extra() {{ 1; }}"),
    )
    .unwrap();
    let err = host
        .reload_from_dir(&src)
        .expect_err("被改动的插件不得热重载");
    assert!(
        matches!(err.signature_status(), Some(SignatureStatus::Invalid(_))),
        "{err}"
    );
    // 旧版本保持可用
    assert_eq!(
        host.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );

    // 重新签名后恢复可重载
    sign::sign_dir(&src, &seed).unwrap();
    host.reload_from_dir(&src).unwrap();
}

#[test]
fn load_manifest_cannot_bypass_signature() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let host = PluginHost::new(policy(true, &[pubkey]), BreakerConfig::default());

    // 未签名目录：公开入口 load_manifest 同样拒绝
    let unsigned = write_plugin(&tmp.path().join("unsigned"), MANIFEST, SCRIPT);
    let manifest = pluginkit::PluginManifest::parse(MANIFEST).unwrap();
    let err = host
        .load_manifest(manifest.clone(), &unsigned)
        .expect_err("load_manifest 不得绕过验签");
    assert_eq!(err.signature_status(), Some(&SignatureStatus::Missing));
    assert!(host.plugin_ids().is_empty());

    // 已签名目录 + 调用方手里改过的 manifest（多要一个权限）：
    // 签名盖的是磁盘上那份，换一份来装必须拒绝
    let signed = write_plugin(&tmp.path().join("signed"), MANIFEST, SCRIPT);
    sign::sign_dir(&signed, &seed).unwrap();
    let mut doctored = manifest.clone();
    doctored.permissions.push("storage".into());
    let err = host
        .load_manifest(doctored, &signed)
        .expect_err("篡改 manifest 参数不得绕过验签");
    assert!(err.to_string().contains("不一致"), "{err}");
    assert!(host.plugin_ids().is_empty());

    // 与磁盘一致的那份照常可装
    let id = host.load_manifest(manifest, &signed).unwrap();
    assert_eq!(id, "signed-demo");
}

#[test]
fn reload_script_rejected_under_require_signed() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let (src, _) = signed_plugin(tmp.path(), &seed);
    let host = PluginHost::new(policy(true, &[pubkey]), BreakerConfig::default());
    host.load_dir(&src).unwrap();
    let err = host
        .reload_script("signed-demo", "fn plugin_init() {}")
        .expect_err("内存源码热重载无签名可验，必须拒绝");
    assert!(err.to_string().contains("require_signed"), "{err}");
    // 旧版本不受影响
    assert_eq!(
        host.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );
}

#[test]
fn pack_output_passes_signed_install() {
    // 作者侧 pack（--key 的库入口）→ 宿主强制验签安装：全链路。
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let src = write_plugin(&tmp.path().join("src"), MANIFEST, SCRIPT);
    let zip = tmp.path().join("packed.zip");
    let packed = pluginkit::pack::pack_grain_zip(&src, &zip, Some(&sign::to_hex(&seed))).unwrap();
    assert_eq!(packed.pubkey_hex.as_deref(), Some(pubkey.as_str()));

    let host = PluginHost::new(policy(false, &[pubkey]), BreakerConfig::default());
    let id = host
        .install_zip_signed(&zip, &tmp.path().join("plugins"))
        .unwrap();
    assert_eq!(id, "signed-demo");
    assert_eq!(
        host.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好")
    );
}

/// `plugin.sig` 是外部输入（安装包 / 磁盘）：垃圾内容——奇数长度、多字节
/// 字符、非 UTF-8 字节、空文件、甚至是個目录——一律判 `Invalid`，不得
/// panic（旧的 parse_hex 按字符下标切片，一行垃圾就能让宿主在验签时崩掉）。
#[test]
fn garbage_sig_file_is_invalid_and_never_panics() {
    let (_, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let host = PluginHost::new(policy(false, &[pubkey]), BreakerConfig::default());
    let dir = write_plugin(&tmp.path().join("garbage"), MANIFEST, SCRIPT);
    let sig_path = dir.join(SIG_FILE);
    let invalid = |label: &str| {
        assert!(
            matches!(host.signature_status(&dir), SignatureStatus::Invalid(_)),
            "{label}: {:?}",
            host.signature_status(&dir)
        );
    };

    for text in ["abc", "aé", "zz", "  ", "🔓🔓🔓", "00 11"] {
        std::fs::write(&sig_path, text).unwrap();
        invalid(&format!("{text:?}"));
    }
    std::fs::write(&sig_path, [0xFF, 0xFE, 0x00, 0xC3]).unwrap();
    invalid("非 UTF-8 字节");
    std::fs::write(&sig_path, "").unwrap();
    invalid("空文件");
    std::fs::remove_file(&sig_path).unwrap();
    std::fs::create_dir(&sig_path).unwrap();
    invalid("plugin.sig 是个目录");

    // 解析器本体：字节级、偶数长度
    assert!(sign::parse_hex("abc").is_err(), "奇数长度");
    assert!(sign::parse_hex("aé").is_err(), "多字节字符");
    assert_eq!(sign::parse_hex("00ff10").unwrap(), vec![0x00, 0xff, 0x10]);
    assert_eq!(sign::parse_hex(" 00FF\n").unwrap(), vec![0x00, 0xff]);
}

#[test]
fn set_require_signed_flips_the_gate_without_touching_loaded_plugins() {
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    // 两个目录用不同 id 与命令名：同 id 会走「先卸载旧的」的安装语义，
    // 命令名全局唯一——重名会让第二个插件 plugin_init 失败，测不到并存
    let unsigned_manifest = MANIFEST.replace("signed-demo", "unsigned-demo");
    let unsigned_script = SCRIPT.replace("\"hi\"", "\"hi-unsigned\"");
    let unsigned = write_plugin(
        &tmp.path().join("unsigned"),
        &unsigned_manifest,
        &unsigned_script,
    );
    let (signed, _) = signed_plugin(&tmp.path().join("signed"), &seed);
    let host = PluginHost::new(policy(true, &[pubkey]), BreakerConfig::default());
    assert!(host.require_signed());
    host.load_dir(&signed).unwrap();

    // 收紧状态下：未签名目录被拒
    let err = host
        .load_dir(&unsigned)
        .expect_err("require_signed 下未签名必须被拒");
    assert_eq!(err.signature_status(), Some(&SignatureStatus::Missing));

    // 放宽：闸门立即对之后的装载生效，已加载的插件原样保留（不卸载、不重载）
    host.set_require_signed(false);
    assert!(!host.require_signed());
    host.load_dir(&unsigned).expect("放宽后未签名目录可加载");
    assert_eq!(
        host.call_command("hi-unsigned", &[]).unwrap(),
        serde_json::json!("你好")
    );
    assert_eq!(
        host.call_command("hi", &[]).unwrap(),
        serde_json::json!("你好"),
        "切换前加载的插件应保持可用"
    );
    // 查询口不受开关影响：未签名目录照样报 Missing
    assert_eq!(host.signature_status(&unsigned), SignatureStatus::Missing);
    // 放宽后内存源码热重载也可用了
    host.reload_script("signed-demo", SCRIPT)
        .expect("放宽后 reload_script 应放行");

    // 再收紧：之后的热重载重新验签；已加载的未签名插件不会被库顺带卸载
    host.set_require_signed(true);
    assert!(host.require_signed());
    assert_eq!(
        host.plugin_ids(),
        ["signed-demo", "unsigned-demo"],
        "库不替宿主卸载——收紧后哪些该卸由调用方决定"
    );
    let err = host
        .reload_from_dir(&unsigned)
        .expect_err("收紧后未签名目录的重载必须被拒");
    assert_eq!(err.signature_status(), Some(&SignatureStatus::Missing));
    // 公钥表不受开关影响：已签名目录仍然验得过
    assert_eq!(host.signature_status(&signed), SignatureStatus::Valid);
}

#[test]
fn unsigned_dir_loaded_while_relaxed_can_be_signed_and_kept_when_tightened() {
    // 开发期的典型来回：放宽 → 加载本地未签名目录 → 在原地签名 → 收紧。
    // 收紧后这个目录的签名有效，宿主重扫时不需要卸载它。
    let (seed, pubkey) = key_pair();
    let tmp = tempfile::tempdir().unwrap();
    let dir = write_plugin(&tmp.path().join("local"), MANIFEST, SCRIPT);
    let host = PluginHost::new(policy(false, &[pubkey]), BreakerConfig::default());
    host.load_dir(&dir).unwrap();
    assert_eq!(host.signature_status(&dir), SignatureStatus::Missing);

    sign::sign_dir(&dir, &seed).unwrap();
    host.set_require_signed(true);
    assert_eq!(
        host.signature_status(&dir),
        SignatureStatus::Valid,
        "原地签名后收紧：签名有效，无需卸载"
    );
    host.reload_from_dir(&dir)
        .expect("签名有效的目录在收紧后仍可重载");
}
