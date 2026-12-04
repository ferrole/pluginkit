//! pluginkit 插件构建工具（作者侧）的命令行入口：只做参数解析和打印，
//! 逻辑都在同名 crate 的库里（宿主可以直接调那些函数）。
//!
//! 子命令：
//! - `grain <plugin_dir>`：把 manifest 入口源码编译成 grain 字节码
//!   （`<entry>.rgrn`），并生成宿主 `has_fn` 用的函数表 sidecar
//!   （`<entry>.rgrn.fns.json`）。编译限额与宿主正式引擎一致。
//! - `pack <plugin_dir> [--out <zip>] [--key-file <seed 文件> | --key <hex_seed>]`：
//!   一步出带签名的 grain 分发 zip（不含源码；见 pluginkit::pack）。
//! - `keygen`：生成 ed25519 密钥对（hex 输出）。
//! - `sign <plugin_dir> --key-file <seed 文件> | --key <hex_seed>`：按
//!   pluginkit::sign 的域分离规则对清单（plugin.toml / plugin.kdl）+ 入口 +
//!   函数表签名，写
//!   `plugin.sig`（签名 + 签发公钥）。推荐 `--key-file`：seed 不进命令行
//!   参数（`ps` 可见），也不留在 shell 历史里。
//! - `new <dir> [--id <id>] [--name <name>] [--force] [--toml]`：脚手架（最小
//!   plugin.kdl + main.rhai；`--toml` 生成兼容写法 plugin.toml）；目录已
//!   存在 / 同级 id 冲突不覆盖。
//! - `install <zip> --root <plugins_root> [--trusted-key <公钥 hex>] [--signed]`：
//!   校验、落盘，不装载（宿主启动时用自己的策略装载）。`--signed` 强制
//!   验签；覆盖安装时打印新旧清单的权限差异。
//! - `list <plugins_root> [--trusted-key <公钥 hex>]`：列出已安装的插件和
//!   签名状态，不装载。
//! - `run <plugin_dir> [--host <pluginkit-host.toml>] [--call <fn> [json 参数…]]`：
//!   用默认策略装载插件目录，可选调一个插件函数，打印结果和插件日志。
//!   没有宿主能力（界面回调、任务执行器、授权集），依赖它们的插件装载会失败；
//!   要那些的用仓库里的 `cli_run` 示例。
//! - `check <plugin_dir> [--host <pluginkit-host.toml>] [--known-permission <p1,p2,…>]`：
//!   加载前静态体检，逐项 ✓/⚠/✗ 清单输出，✗ 非零退出码。权限拼写按
//!   「内置表 + 宿主描述文件」校验：描述文件从插件目录向上自动找
//!   （`pluginkit-host.toml`），也可 `--host` 指定；没有描述文件时非内置
//!   的权限只说明「未校验」，`--known-permission` 可临时补登记。

use std::path::{Path, PathBuf};

use pluginkit::manifest::Distribution;
use pluginkit::sign::SignatureStatus;
use pluginkit::sign::{self, SIG_FILE};
use pluginkit_build::{
    Call, CheckOptions, InstallRequest, ScaffoldOptions, check, compile_grain, install, keygen,
    list_installed, new_plugin, pack_dir, permissions_of, run,
};

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first() else {
        print_usage();
        std::process::exit(2);
    };
    let result = match cmd.as_str() {
        "grain" => cmd_grain(args.get(1).map(String::as_str)),
        "pack" => cmd_pack(&args[1..]),
        "keygen" => cmd_keygen(),
        "sign" => cmd_sign(&args[1..]),
        "new" => cmd_new(&args[1..]),
        "check" => cmd_check(&args[1..]),
        "install" => cmd_install(&args[1..]),
        "list" => cmd_list(&args[1..]),
        "run" => cmd_run(&args[1..]),
        _ => {
            print_usage();
            std::process::exit(2);
        }
    };
    if let Err(e) = result {
        eprintln!("错误: {e}");
        std::process::exit(1);
    }
}

fn print_usage() {
    eprintln!("用法:");
    eprintln!("  pluginkit-build new <dir> [--id <id>] [--name <name>] [--force] [--toml]");
    eprintln!(
        "      生成插件脚手架（plugin.kdl + 最小 main.rhai；--toml 生成兼容写法 plugin.toml）。"
    );
    eprintln!("      示例: pluginkit-build new my-plugin && pluginkit-build check my-plugin");
    eprintln!(
        "  pluginkit-build check <plugin_dir> [--host <pluginkit-host.toml>] [--known-permission <p1,p2,…>]"
    );
    eprintln!("      加载前静态体检（逐项 ✓/⚠/✗；✗ 使退出码非 0，⚠ 仅为启发式提示）。");
    eprintln!("      宿主自己的权限按宿主描述文件校验：从插件目录向上自动找 pluginkit-host.toml，");
    eprintln!("      或 --host 指定；--known-permission（可重复给）临时补登记。");
    eprintln!("      示例输出:");
    eprintln!("        check: plugins/cover-scraper");
    eprintln!("        ✓ plugin.kdl 解析（id=cover-scraper v0.1.0，api_version=1，source 模式）");
    eprintln!("        ✓ 权限拼写（9 项全部已知）");
    eprintln!("        ✓ 入口 main.rhai 存在（16733 字节）");
    eprintln!("        ✓ 脚本编译通过（热重载预检同限额，28 个顶层 fn）");
    eprintln!("        ✓ plugin.sig 存在（签发公钥 <hex>；是否可信由宿主公钥表决定）");
    eprintln!("        ✓ net_urls（无网络出站声明）");
    eprintln!("        check 结果: 0 项失败, 0 项警告");
    eprintln!(
        "  pluginkit-build install <zip> --root <plugins_root> [--trusted-key <公钥 hex>] [--signed]"
    );
    eprintln!("      校验、落盘，不装载。--signed 强制验签，需要 --trusted-key（可重复给）。");
    eprintln!("  pluginkit-build list <plugins_root> [--trusted-key <公钥 hex>]");
    eprintln!("      列出已安装的插件和签名状态。");
    eprintln!(
        "  pluginkit-build run <plugin_dir> [--host <pluginkit-host.toml>] [--call <fn> [json 参数…]]"
    );
    eprintln!("      装载插件目录，可选调一个插件函数，打印结果和插件日志。");
    eprintln!("  pluginkit-build grain <plugin_dir>");
    eprintln!(
        "  pluginkit-build pack <plugin_dir> [--out <zip>] [--key-file <seed 文件> | --key <hex_seed>]"
    );
    eprintln!("  pluginkit-build keygen");
    eprintln!("  pluginkit-build sign <plugin_dir> --key-file <seed 文件> | --key <hex_seed>");
}

/// 解析签发密钥：`--key-file <path>`（文件内容 = keygen 打印的 seed hex）
/// 或 `--key <hex>`，两者只能给一个。错误信息不带密钥内容。
fn resolve_seed(opts: &[(String, String)]) -> Result<Option<[u8; 32]>, String> {
    let find = |name: &str| opts.iter().find(|(k, _)| k == name).map(|(_, v)| v);
    match (find("key-file"), find("key")) {
        (Some(_), Some(_)) => Err("--key-file 与 --key 只能给一个".into()),
        (Some(path), None) => {
            let text = std::fs::read_to_string(path)
                .map_err(|e| format!("读密钥文件 {path:?} 失败: {e}"))?;
            let seed = sign::parse_key32(&text).map_err(|e| format!("密钥文件 {path:?}: {e}"))?;
            Ok(Some(seed))
        }
        (None, Some(hex)) => sign::parse_key32(hex).map(Some),
        (None, None) => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// grain 编译
// ---------------------------------------------------------------------------

fn cmd_grain(dir: Option<&str>) -> Result<(), String> {
    let dir = Path::new(dir.ok_or("缺少 plugin_dir 参数")?);
    let artifact = compile_grain(dir)?;
    println!(
        "OK: {} → {}（{} 字节，{} 个函数）\n分发物: {} / {} / {}（不含 .rhai 源码）",
        artifact.entry,
        artifact.artifact_path.display(),
        artifact.bytes,
        artifact.fn_count,
        artifact.manifest_path.display(),
        artifact.artifact_path.display(),
        artifact.fn_table_path.display(),
    );
    println!(
        "签名: pluginkit-build sign <dir> --key <seed>（产物 {}）",
        dir.join(SIG_FILE).display()
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// ed25519 签发
// ---------------------------------------------------------------------------

/// 解析 `positional --flag value` 形式的参数；`bool_flags` 里的开关不带值
/// （如 `--force`），其余 `--flag` 取下一个参数为值（缺值时静默丢弃，同旧行为）。
fn parse_opts_with(
    args: &[String],
    bool_flags: &[&str],
) -> (Option<String>, Vec<(String, String)>) {
    let mut positional = None;
    let mut opts = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i].starts_with("--") {
            let name = args[i].trim_start_matches("--").to_string();
            if bool_flags.contains(&name.as_str()) {
                opts.push((name, "true".into()));
                i += 1;
            } else if let Some(v) = args.get(i + 1) {
                opts.push((name, v.clone()));
                i += 2;
            } else {
                i += 2;
            }
        } else {
            if positional.is_none() {
                positional = Some(args[i].clone());
            }
            i += 1;
        }
    }
    (positional, opts)
}

/// 兼容旧签名：无布尔旗标的解析。
fn parse_opts(args: &[String]) -> (Option<String>, Vec<(String, String)>) {
    parse_opts_with(args, &[])
}

fn cmd_pack(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts(args);
    let src = Path::new(positional.as_deref().ok_or("缺少 plugin_dir")?);
    let seed = resolve_seed(&opts)?;
    let out = opts
        .iter()
        .find(|(k, _)| k == "out")
        .map(|(_, v)| PathBuf::from(v));

    let result = pack_dir(src, out.as_deref(), seed.as_ref())?;
    println!("OK: {}", result.zip_path.display());
    for (name, len) in &result.files {
        println!("  {name}  {len} 字节");
    }
    match &result.pubkey_hex {
        Some(pk) => {
            println!(
                "公钥（宿主 trusted_signing_keys）: {pk}\n（宿主的强制验签安装 / require_signed 只认这张表里的公钥）"
            )
        }
        None => println!("未签名：宿主的安装入口强制验签，这个包装不上"),
    }
    Ok(())
}

fn cmd_install(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts_with(args, &["signed"]);
    let zip = Path::new(positional.as_deref().ok_or("缺少 <zip>")?);
    let root = PathBuf::from(opt(&opts, "root").ok_or("缺少 --root <插件目录>")?);
    let trusted_keys = trusted_keys(&opts)?;
    let require_signature = opts.iter().any(|(k, _)| k == "signed");
    if require_signature && trusted_keys.is_empty() {
        return Err("--signed 需要至少一个 --trusted-key <公钥 hex>".into());
    }
    let outcome = install(
        zip,
        &root,
        InstallRequest {
            trusted_keys,
            require_signature,
        },
    )?;
    let manifest = &outcome.manifest;
    println!("已安装 {} v{}（未装载）", manifest.id, manifest.version);
    match &outcome.change {
        Some(diff) if diff.is_expansion() => {
            println!("覆盖安装，新版本比旧版本多要了:");
            for p in &diff.permissions_added {
                println!("  + 权限 {p}");
            }
            for u in &diff.net_urls_added {
                println!("  + 出站地址 {u}");
            }
        }
        Some(_) => println!("覆盖安装，新版本没有多要权限或出站地址"),
        None => println!("申请的权限: {}", permissions_of(manifest)),
    }
    Ok(())
}

fn cmd_list(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts(args);
    let root = Path::new(positional.as_deref().ok_or("缺少 <plugins_root>")?);
    let keys = trusted_keys(&opts)?;
    let plugins = list_installed(root, &keys)?;
    for plugin in &plugins {
        let distribution = match plugin.manifest.distribution {
            Distribution::Source => "source",
            Distribution::Grain => "grain",
        };
        let signature = match &plugin.signature {
            SignatureStatus::Valid => "有效".to_string(),
            SignatureStatus::Missing => "未签名".to_string(),
            // 没给可信公钥时，有签名的包一律归到「不可信」：能看出它是谁签的
            SignatureStatus::Untrusted { signer } if keys.is_empty() => {
                format!("已签名，签发公钥 {signer}（没给 --trusted-key，判断不了是否可信）")
            }
            status => status.to_string(),
        };
        println!(
            "{:<24} v{:<10} {:<6} {}（签名: {}）",
            plugin.manifest.id,
            plugin.manifest.version,
            distribution,
            plugin.manifest.name,
            signature
        );
    }
    if plugins.is_empty() {
        println!("（没有已安装的插件）");
    }
    Ok(())
}

/// 解析 `run` 的参数：`<plugin_dir>`、`--host <文件>`、`--call <函数> [json 参数…]`。
fn parse_run_args(args: &[String]) -> Result<(PathBuf, Option<PathBuf>, Option<Call>), String> {
    let mut dir = None;
    let mut host_file = None;
    let mut call: Option<Call> = None;
    let mut rest = args;
    while let Some(flag) = rest.first() {
        match flag.as_str() {
            "--call" => {
                let function = rest.get(1).ok_or("--call 后面要跟函数名")?.clone();
                let mut args = Vec::new();
                rest = &rest[2..];
                while let Some(arg) = rest.first().filter(|a| !a.starts_with("--")) {
                    args.push(
                        serde_json::from_str(arg)
                            .map_err(|e| format!("参数 {arg:?} 不是合法 JSON: {e}"))?,
                    );
                    rest = &rest[1..];
                }
                call = Some(Call { function, args });
            }
            "--host" => {
                host_file = Some(PathBuf::from(rest.get(1).ok_or("--host 后面要跟文件路径")?));
                rest = &rest[2..];
            }
            _ => {
                if dir.is_none() && !flag.starts_with("--") {
                    dir = Some(PathBuf::from(&rest[0]));
                    rest = &rest[1..];
                } else {
                    return Err(format!("不认识的参数 {flag:?}"));
                }
            }
        }
    }
    Ok((dir.ok_or("缺少 <plugin_dir>")?, host_file, call))
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    let (dir, host_file, call) = parse_run_args(args)?;
    let outcome = run(&dir, host_file.as_deref(), call)?;
    if let Some(error) = outcome.error {
        // 失败时已有的输出和日志跟着错误一起出去：插件自己打的错误多半就在里面
        let mut message = error;
        if !outcome.lines.is_empty() {
            message.push('\n');
            message.push_str(&outcome.lines.join("\n"));
        }
        return Err(message);
    }
    for line in &outcome.lines {
        println!("{line}");
    }
    Ok(())
}

fn opt<'a>(opts: &'a [(String, String)], name: &str) -> Option<&'a str> {
    opts.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

fn trusted_keys(opts: &[(String, String)]) -> Result<Vec<String>, String> {
    opts.iter()
        .filter(|(k, _)| k == "trusted-key")
        .map(|(_, v)| {
            sign::parse_key32(v)
                .map_err(|_| format!("--trusted-key 不是 32 字节的公钥 hex: {v}"))?;
            Ok(v.to_ascii_lowercase())
        })
        .collect()
}

fn cmd_keygen() -> Result<(), String> {
    let pair = keygen();
    println!("seed (保密，签发用): {}", pair.seed_hex);
    println!("public key (下发宿主验签): {}", pair.public_key_hex);
    Ok(())
}

fn cmd_sign(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts(args);
    let dir = Path::new(positional.as_deref().ok_or("缺少 plugin_dir")?);
    let Some(seed) = resolve_seed(&opts)? else {
        return Err("缺少 --key-file <seed 文件> 或 --key <hex_seed>".into());
    };
    let pubkey = sign::sign_dir(dir, &seed).map_err(|e| e.to_string())?;
    let sig_path = dir.join(SIG_FILE);
    println!("OK: 已签名 → {}", sig_path.display());
    println!("签发公钥（宿主 trusted_signing_keys）: {pubkey}");
    Ok(())
}

// ---------------------------------------------------------------------------
// new：脚手架
// ---------------------------------------------------------------------------

fn cmd_new(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts_with(args, &["force", "toml"]);
    let dir_arg = positional.as_deref().ok_or("缺少 <dir> 参数")?;
    let dir = Path::new(dir_arg);
    let made = new_plugin(
        dir,
        ScaffoldOptions {
            id: opt(&opts, "id"),
            name: opt(&opts, "name"),
            force: opts.iter().any(|(k, _)| k == "force"),
            toml: opts.iter().any(|(k, _)| k == "toml"),
        },
    )?;
    println!("OK: 脚手架已生成 → {}", dir.display());
    println!(
        "  {}（id={}）+ main.rhai（最小命令示例）",
        made.manifest_file, made.id
    );
    println!("下一步:");
    println!("  pluginkit-build check {dir_arg}   # 装载前体检");
    println!("  pluginkit-build grain {dir_arg}   # grain 分发（可选）");
    Ok(())
}

// ---------------------------------------------------------------------------
// check：加载前静态体检
// ---------------------------------------------------------------------------

fn cmd_check(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts(args);
    let dir = Path::new(positional.as_deref().ok_or("缺少 plugin_dir 参数")?);
    println!("check: {}", dir.display());
    let known_permissions = opts
        .iter()
        .filter(|(k, _)| k == "known-permission")
        .flat_map(|(_, v)| v.split(','))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    let report = check(
        dir,
        CheckOptions {
            host_file: opt(&opts, "host").map(PathBuf::from),
            known_permissions,
        },
    );
    for item in &report.items {
        println!("{item}");
    }
    if report.has_errors() {
        return Err(report.summary());
    }
    println!("{}", report.summary());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn run_args_are_parsed_into_dir_host_and_call() {
        let (dir, host, call) = parse_run_args(&args(&["p"])).unwrap();
        assert_eq!(dir, PathBuf::from("p"));
        assert_eq!((host, call), (None, None));

        let (dir, host, call) = parse_run_args(&args(&[
            "p",
            "--host",
            "a.toml",
            "--host",
            "h.toml",
            "--call",
            "f",
            "1",
            "{\"n\": 3}",
        ]))
        .unwrap();
        assert_eq!(dir, PathBuf::from("p"));
        // 同一个开关给多次：取最后一个
        assert_eq!(host, Some(PathBuf::from("h.toml")));
        assert_eq!(
            call,
            Some(Call {
                function: "f".into(),
                args: vec![1.into(), serde_json::json!({ "n": 3 })],
            })
        );
    }

    #[test]
    fn run_rejects_malformed_arguments() {
        assert!(
            parse_run_args(&args(&["--call", "f", "not json"]))
                .unwrap_err()
                .contains("不是合法 JSON")
        );
        assert_eq!(
            parse_run_args(&args(&["--nope"])).unwrap_err(),
            "不认识的参数 \"--nope\""
        );
    }

    #[test]
    fn missing_positionals_and_flags_values_are_errors() {
        assert_eq!(parse_run_args(&[]).unwrap_err(), "缺少 <plugin_dir>");
        assert_eq!(
            parse_run_args(&args(&["--call"])).unwrap_err(),
            "--call 后面要跟函数名"
        );
        assert_eq!(
            parse_run_args(&args(&["--host"])).unwrap_err(),
            "--host 后面要跟文件路径"
        );
        assert_eq!(cmd_grain(None).unwrap_err(), "缺少 plugin_dir 参数");
        assert_eq!(cmd_check(&[]).unwrap_err(), "缺少 plugin_dir 参数");
        assert!(
            cmd_list(&args(&[]))
                .unwrap_err()
                .contains("缺少 <plugins_root>")
        );
        assert!(cmd_new(&[]).unwrap_err().contains("缺少 <dir>"));
        assert!(
            cmd_sign(&args(&["dir"]))
                .unwrap_err()
                .contains("缺少 --key-file")
        );
    }

    #[test]
    fn trusted_keys_are_validated_and_lowercased() {
        let opts = vec![
            ("trusted-key".to_string(), "AB".repeat(32)),
            ("other".to_string(), "zz".to_string()),
        ];
        assert_eq!(trusted_keys(&opts).unwrap(), ["ab".repeat(32)]);
        assert!(
            trusted_keys(&[("trusted-key".into(), "not-hex".into())])
                .unwrap_err()
                .contains("--trusted-key 不是 32 字节的公钥 hex")
        );
    }

    #[test]
    fn seed_comes_from_exactly_one_of_key_file_and_key() {
        let seed = "11".repeat(32);
        assert_eq!(
            resolve_seed(&[("key".into(), seed.clone())]).unwrap(),
            Some([0x11; 32])
        );
        assert_eq!(resolve_seed(&[]).unwrap(), None);
        assert_eq!(
            resolve_seed(&[
                ("key".into(), seed.clone()),
                ("key-file".into(), "k".into()),
            ])
            .unwrap_err(),
            "--key-file 与 --key 只能给一个"
        );
    }

    #[test]
    fn signed_install_needs_a_trusted_key() {
        let err = cmd_install(&args(&["p.zip", "--root", "plugins", "--signed"])).unwrap_err();
        assert!(err.contains("--trusted-key"), "{err}");
        let err = cmd_install(&args(&[
            "p.zip",
            "--root",
            "plugins",
            "--trusted-key",
            "not-hex",
        ]))
        .unwrap_err();
        assert!(err.contains("公钥 hex"), "{err}");
    }
}
