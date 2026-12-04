//! 命令行入口端到端：退出码和输出。逻辑本身在各个模块的单元测试里。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn build(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_pluginkit-build"))
        .args(args)
        .output()
        .unwrap()
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn str(path: &Path) -> &str {
    path.to_str().unwrap()
}

const PLUGIN_TOML: &str = "id = \"cli-demo\"\nname = \"CLI Demo\"\nversion = \"0.1.0\"\napi_version = 1\npermissions = [\"commands\"]\n";
const PLUGIN_TOML_V2: &str = "id = \"cli-demo\"\nname = \"CLI Demo\"\nversion = \"0.2.0\"\napi_version = 1\npermissions = [\"commands\", \"storage\"]\nnet_urls = [\"https://api.example.com/*\"]\n";
const SCRIPT: &str =
    "fn plugin_init() { register_command(\"hi\", \"say_hi\"); }\nfn say_hi() { \"你好\"; }\n";

fn plugin_zip(path: &Path, manifest: &str) -> PathBuf {
    let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    let opts =
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for (name, content) in [("plugin.toml", manifest), ("main.rhai", SCRIPT)] {
        w.start_file(name, opts).unwrap();
        w.write_all(content.as_bytes()).unwrap();
    }
    let zip = path.with_file_name(format!(
        "{}.zip",
        path.file_name().unwrap().to_string_lossy()
    ));
    std::fs::write(&zip, w.finish().unwrap().into_inner()).unwrap();
    zip
}

fn row(version: &str, signature: &str) -> String {
    format!(
        "{:<24} v{:<10} {:<6} {}（签名: {}）\n",
        "cli-demo", version, "source", "CLI Demo", signature
    )
}

#[test]
fn new_then_check_passes_and_a_bad_handler_fails_the_run() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().join("demo");

    let out = build(&["new", str(&dir)]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stdout).contains("plugin.kdl（id=demo）"));

    let out = build(&["check", str(&dir)]);
    let stdout = text(&out.stdout);
    assert!(out.status.success(), "{stdout}{}", text(&out.stderr));
    assert!(
        stdout.starts_with(&format!(
            "check: {}\n✓ plugin.kdl 解析（id=demo v0.1.0",
            dir.display()
        )),
        "{stdout}"
    );
    assert!(stdout.contains("⚠ 未签名（缺 plugin.sig）"));
    assert!(
        stdout.ends_with("check 结果: 0 项失败, 1 项警告\n"),
        "{stdout}"
    );

    // handler 写错：✗ 进 stdout，结论进 stderr，退出码非 0
    std::fs::write(
        dir.join("main.rhai"),
        "fn plugin_init() { register_command(\"hello\", \"nope\"); }\n",
    )
    .unwrap();
    let out = build(&["check", str(&dir)]);
    assert!(!out.status.success());
    assert!(
        text(&out.stdout).contains(
            "✗ register_* handler 校验: register_command 的 handler \"nope\" 在脚本中无同名顶层 fn（登记时会报错）"
        )
    );
    assert_eq!(text(&out.stderr), "错误: check 结果: 1 项失败, 1 项警告\n");

    // 清单读不出：只有一项 ✗
    let missing = tmp.path().join("missing");
    let out = build(&["check", str(&missing)]);
    assert!(!out.status.success());
    assert_eq!(text(&out.stdout).lines().count(), 2);
}

#[test]
fn install_sign_and_list_print_what_the_docs_show() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plugins");
    std::fs::create_dir(&root).unwrap();

    let out = build(&["list", str(&root)]);
    assert!(out.status.success());
    assert_eq!(text(&out.stdout), "（没有已安装的插件）\n");

    let out = build(&["install", "nope.zip", "--root", str(&root), "--signed"]);
    assert_eq!(
        text(&out.stderr),
        "错误: --signed 需要至少一个 --trusted-key <公钥 hex>\n"
    );

    let out = build(&[
        "install",
        str(&plugin_zip(&tmp.path().join("v1"), PLUGIN_TOML)),
        "--root",
        str(&root),
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "已安装 cli-demo v0.1.0（未装载）\n申请的权限: commands\n"
    );
    let out = build(&["list", str(&root)]);
    assert_eq!(text(&out.stdout), row("0.1.0", "未签名"));

    // 覆盖安装：多要的权限和出站地址逐行列出
    let out = build(&[
        "install",
        str(&plugin_zip(&tmp.path().join("v2"), PLUGIN_TOML_V2)),
        "--root",
        str(&root),
    ]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert_eq!(
        text(&out.stdout),
        "已安装 cli-demo v0.2.0（未装载）\n覆盖安装，新版本比旧版本多要了:\n  + 权限 storage\n  + 出站地址 https://api.example.com/*\n"
    );

    // keygen 的 seed 能直接签发；签过之后 list 看得出是谁签的
    let out = build(&["keygen"]);
    assert!(out.status.success());
    let seed = text(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("seed (保密，签发用): "))
        .unwrap()
        .to_string();
    let plugin = root.join("cli-demo");
    let out = build(&["sign", str(&plugin), "--key", &seed]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let pubkey = text(&out.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("签发公钥（宿主 trusted_signing_keys）: "))
        .unwrap()
        .to_string();
    let out = build(&["list", str(&root)]);
    assert_eq!(
        text(&out.stdout),
        row(
            "0.2.0",
            &format!("已签名，签发公钥 {pubkey}（没给 --trusted-key，判断不了是否可信）")
        )
    );
    let out = build(&["list", str(&root), "--trusted-key", &pubkey]);
    assert_eq!(text(&out.stdout), row("0.2.0", "有效"));
    let out = build(&["list", str(&root), "--trusted-key", "not-hex"]);
    assert_eq!(
        text(&out.stderr),
        "错误: --trusted-key 不是 32 字节的公钥 hex: not-hex\n"
    );

    let missing = tmp.path().join("missing");
    let out = build(&["list", str(&missing)]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!("错误: 目录不存在: {}\n", missing.display())
    );
}

#[test]
fn unknown_commands_and_missing_arguments_exit_with_2_and_1() {
    let out = build(&["nope"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(text(&out.stderr).starts_with("用法:"));

    assert_eq!(build(&[]).status.code(), Some(2));

    let out = build(&["check"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(text(&out.stderr), "错误: 缺少 plugin_dir 参数\n");
}
