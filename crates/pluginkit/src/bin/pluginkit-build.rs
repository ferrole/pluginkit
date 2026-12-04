//! pluginkit 插件构建工具（作者侧）。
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

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use pluginkit::HostDescriptor;
use pluginkit::permission_diff;
use pluginkit::plugin::build_probe_engine;
use pluginkit::sign::{self, SIG_FILE};
use pluginkit::{BreakerConfig, InstallOptions, PluginHost, PluginManifest, SandboxPolicy};
use rhai::grain::Compiler;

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
    let (manifest_path, manifest) =
        pluginkit::manifest::read_dir_manifest(dir).map_err(|e| e.to_string())?;
    let script_path = dir.join(&manifest.entry);
    let script =
        std::fs::read_to_string(&script_path).map_err(|e| format!("读入口脚本失败: {e}"))?;

    // 与宿主正式引擎同限额编译（预检语义：初载通过、宿主拒绝不该发生）
    let engine = build_probe_engine(&SandboxPolicy::default());
    let ast = engine
        .compile(&script)
        .map_err(|e| format!("源码编译失败: {e}"))?;

    let program = Compiler::new().compile(&ast);
    let residual = program.residual_count();
    if residual > 0 {
        let unsupported = program
            .first_unsupported()
            .map_or_else(String::new, |(what, pos)| {
                format!("首个不支持构造: {what} {pos}")
            });
        return Err(format!(
            "有 {residual} 个 AST 节点无法降级为字节码（write 会拒绝）。{unsupported}"
        ));
    }
    let bytes = program
        .write()
        .map_err(|e| format!("写出字节码失败: {e}"))?;

    let artifact_path = dir.join(format!("{}.rgrn", manifest.entry));
    std::fs::write(&artifact_path, &bytes)
        .map_err(|e| format!("写 {artifact_path:?} 失败: {e}"))?;

    // 函数表 sidecar：宿主 grain 模式的 has_fn 数据源（Program 不公开
    // 函数枚举 API，编译期有 AST，在这里固化；可伪造但无害——完整性由签名管）。
    let fns: Vec<sign::FnEntry> = ast
        .iter_functions()
        .map(|f| sign::FnEntry {
            name: f.name.to_string(),
            argc: f.params.len(),
        })
        .collect();
    let fn_count = fns.len();
    let fns_path = dir.join(format!("{}.fns.json", manifest.entry));
    std::fs::write(&fns_path, serde_json::to_vec_pretty(&fns).unwrap())
        .map_err(|e| format!("写 {fns_path:?} 失败: {e}"))?;

    println!(
        "OK: {} → {}（{} 字节，{} 个函数）\n分发物: {} / {} / {}（不含 .rhai 源码）",
        manifest.entry,
        artifact_path.display(),
        bytes.len(),
        fn_count,
        manifest_path.display(),
        artifact_path.display(),
        fns_path.display(),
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
    let key_hex = resolve_seed(&opts)?.map(|seed| sign::to_hex(&seed));
    let out = opts
        .iter()
        .find(|(k, _)| k == "out")
        .map(|(_, v)| std::path::PathBuf::from(v));

    // 缺省输出：<src>/dist/<id>-<version>-grain.zip
    let (_, manifest) =
        pluginkit::manifest::read_dir_manifest(src).map_err(|e| format!("读清单失败: {e}"))?;
    let out = out.unwrap_or_else(|| {
        src.join("dist")
            .join(format!("{}-{}-grain.zip", manifest.id, manifest.version))
    });

    let result = pluginkit::pack::pack_grain_zip(src, &out, key_hex.as_deref())
        .map_err(|e| e.to_string())?;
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
    for line in install(args)? {
        println!("{line}");
    }
    Ok(())
}

fn cmd_list(args: &[String]) -> Result<(), String> {
    for line in list(args)? {
        println!("{line}");
    }
    Ok(())
}

fn cmd_run(args: &[String]) -> Result<(), String> {
    for line in run(args)? {
        println!("{line}");
    }
    Ok(())
}

/// 装载插件目录，可选调一个插件函数。从插件目录向上找到宿主描述文件时
/// 一并登记（宿主自己的权限算已知）；装载或调用失败时先打印已有的日志
/// 再报错。
fn run(args: &[String]) -> Result<Vec<String>, String> {
    let mut dir = None;
    let mut host_file = None;
    let mut call: Option<(String, Vec<String>)> = None;
    let mut rest = args;
    while let Some(flag) = rest.first() {
        match flag.as_str() {
            "--call" => {
                let name = rest.get(1).ok_or("--call 后面要跟函数名")?.clone();
                let mut json_args = Vec::new();
                rest = &rest[2..];
                while let Some(arg) = rest.first().filter(|a| !a.starts_with("--")) {
                    json_args.push(arg.clone());
                    rest = &rest[1..];
                }
                call = Some((name, json_args));
            }
            "--host" => {
                host_file = Some(rest.get(1).ok_or("--host 后面要跟文件路径")?.clone());
                rest = &rest[2..];
            }
            _ => {
                if dir.is_none() && !flag.starts_with("--") {
                    dir = Some(rest[0].clone());
                    rest = &rest[1..];
                } else {
                    return Err(format!("不认识的参数 {flag:?}"));
                }
            }
        }
    }
    let dir = PathBuf::from(dir.ok_or("缺少 <plugin_dir>")?);
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let mut discovered_host = None;
    match host_file {
        Some(path) => {
            let src = std::fs::read_to_string(&path)
                .map_err(|e| format!("宿主描述文件 {path:?} 读取失败: {e}"))?;
            let descriptor =
                HostDescriptor::parse(&src).map_err(|e| format!("宿主描述文件 {path:?} {e}"))?;
            host.install_host_descriptor(&descriptor);
            discovered_host = Some(PathBuf::from(path));
        }
        None => {
            if let Some(found) = HostDescriptor::discover(&dir)? {
                host.install_host_descriptor(&found.1);
                discovered_host = Some(found.0);
            }
        }
    }
    let mut out = Vec::new();
    if let Some(path) = discovered_host {
        out.push(format!("宿主描述: {}", path.display()));
    }
    let mut failure = None;
    let id = match host.load_dir(&dir) {
        Ok(id) => {
            let manifest = host.manifest_of(&id).ok_or("装载后读不到清单")?;
            out.push(format!(
                "已加载 {id} v{}（权限: {}）",
                manifest.version,
                permissions_of(&manifest)
            ));
            Some(id)
        }
        Err(e) => {
            failure = Some(e.to_string());
            None
        }
    };
    if let (Some(id), Some((name, json_args))) = (id, call) {
        let args: Vec<serde_json::Value> = match json_args
            .iter()
            .map(|a| serde_json::from_str(a).map_err(|e| format!("参数 {a:?} 不是合法 JSON: {e}")))
            .collect::<Result<_, _>>()
        {
            Ok(args) => args,
            Err(e) => {
                failure = Some(e);
                Vec::new()
            }
        };
        if failure.is_none() {
            match host.call_plugin_fn(&id, &name, &args) {
                Ok(v) => out.push(format!("{name} = {v}")),
                Err(e) => failure = Some(format!("调用 {name} 失败: {e}")),
            }
        }
    }
    let logs: Vec<String> = host
        .take_logs()
        .into_iter()
        .map(|log| format!("[{:?}] {}", log.level, log.message))
        .collect();
    match failure {
        // 失败时日志跟着错误一起出去：插件自己打的错误多半就在里面
        Some(error) if logs.is_empty() => Err(error),
        Some(error) => Err(format!("{error}\n{}", logs.join("\n"))),
        None => {
            out.extend(logs);
            Ok(out)
        }
    }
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

/// `plugins_root` 下带清单（`plugin.toml` / `plugin.kdl`）的一级目录和它
/// 的清单，按目录名排序。点开头的目录（staging、被换下的旧版本）和读不出
/// 清单的目录跳过。
fn installed(root: &Path) -> Vec<(PathBuf, PluginManifest)> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(root)
        .map(|entries| {
            let mut dirs: Vec<_> = entries
                .filter_map(|e| e.ok().map(|e| e.path()))
                .filter(|p| p.is_dir())
                .collect();
            dirs.sort();
            dirs
        })
        // 还没装过任何插件：根目录不存在是正常的
        .unwrap_or_default();
    dirs.retain(|p| {
        !p.file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with('.'))
    });
    dirs.into_iter()
        .filter_map(|dir| {
            let (_, manifest) = pluginkit::manifest::read_dir_manifest(&dir).ok()?;
            Some((dir, manifest))
        })
        .collect()
}

fn permissions_of(m: &PluginManifest) -> String {
    let mut parts: Vec<String> = m.permissions.clone();
    parts.extend(m.net_urls.iter().map(|u| format!("出站地址 {u}")));
    if parts.is_empty() {
        "（无）".into()
    } else {
        parts.join("，")
    }
}

/// 只校验、落盘，不装载：这里没有宿主能力（界面、任务执行器、授权集），
/// 装载的结果不代表插件在宿主里的表现。
fn install(args: &[String]) -> Result<Vec<String>, String> {
    let (positional, opts) = parse_opts_with(args, &["signed"]);
    let zip = Path::new(positional.as_deref().ok_or("缺少 <zip>")?);
    let root = PathBuf::from(opt(&opts, "root").ok_or("缺少 --root <插件目录>")?);
    let keys = trusted_keys(&opts)?;
    let require_signature = opts.iter().any(|(k, _)| k == "signed");
    if require_signature && keys.is_empty() {
        return Err("--signed 需要至少一个 --trusted-key <公钥 hex>".into());
    }
    // 新版本落盘后旧清单就没了：比对权限要先记下来
    let before = installed(&root);
    let policy = SandboxPolicy {
        trusted_signing_keys: keys,
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    let id = host
        .install_zip_with(
            zip,
            &root,
            InstallOptions {
                require_signature,
                load: false,
            },
        )
        .map_err(|e| format!("{e}"))?;
    let new = &installed(&root)
        .into_iter()
        .find(|(_, m)| m.id == id)
        .map(|(_, m)| m)
        .ok_or("落盘后读不到清单")?;

    let mut out = vec![format!("已安装 {id} v{}（未装载）", new.version)];
    match before.iter().find(|(_, m)| m.id == id) {
        Some((_, old)) => {
            let diff = permission_diff(old, new);
            if diff.is_expansion() {
                out.push("覆盖安装，新版本比旧版本多要了:".into());
                for p in &diff.permissions_added {
                    out.push(format!("  + 权限 {p}"));
                }
                for u in &diff.net_urls_added {
                    out.push(format!("  + 出站地址 {u}"));
                }
            } else {
                out.push("覆盖安装，新版本没有多要权限或出站地址".into());
            }
        }
        None => out.push(format!("申请的权限: {}", permissions_of(new))),
    }
    Ok(out)
}

fn list(args: &[String]) -> Result<Vec<String>, String> {
    let (positional, opts) = parse_opts(args);
    let root = Path::new(positional.as_deref().ok_or("缺少 <plugins_root>")?);
    if !root.is_dir() {
        return Err(format!("目录不存在: {}", root.display()));
    }
    let keys = trusted_keys(&opts)?;
    let mut out = Vec::new();
    for (dir, m) in installed(root) {
        let distribution = match m.distribution {
            pluginkit::manifest::Distribution::Source => "source",
            pluginkit::manifest::Distribution::Grain => "grain",
        };
        let signature = match sign::verify_dir(&dir, &keys) {
            sign::SignatureStatus::Valid => "有效".to_string(),
            sign::SignatureStatus::Missing => "未签名".to_string(),
            // 没给可信公钥时，有签名的包一律归到「不可信」：能看出它是谁签的
            sign::SignatureStatus::Untrusted { signer } if keys.is_empty() => {
                format!("已签名，签发公钥 {signer}（没给 --trusted-key，判断不了是否可信）")
            }
            status => status.to_string(),
        };
        out.push(format!(
            "{:<24} v{:<10} {:<6} {}（签名: {}）",
            m.id, m.version, distribution, m.name, signature
        ));
    }
    if out.is_empty() {
        out.push("（没有已安装的插件）".into());
    }
    Ok(out)
}

fn cmd_keygen() -> Result<(), String> {
    use rand_core::OsRng;
    let sk = ed25519_dalek::SigningKey::generate(&mut OsRng);
    println!("seed (保密，签发用): {}", sign::to_hex(&sk.to_bytes()));
    println!(
        "public key (下发宿主验签): {}",
        sign::to_hex(&sk.verifying_key().to_bytes())
    );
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

/// plugin.kdl 模板（脚手架的缺省写法）。`@ID@` / `@NAME@` 由生成时替换
/// （理由同下面的 TOML 模板）。
const TEMPLATE_KDL: &str = r#"// 插件清单（pluginkit-build new 生成）。
// 字段说明见 pluginkit 的 README；写成 plugin.toml 也行，两个文件只能有其中一个。
id "@ID@"
name "@NAME@"
version "0.1.0"
api_version 1
// 入口脚本（相对本目录）。distribution 缺省 source（.rhai 源码交付）；
// 源码不出作者机器的 grain 字节码分发见 `pluginkit-build grain` / `pack`。
entry "main.rhai"
// 面向某个宿主的插件再写宿主在 pluginkit-host.toml 里声明的 id，别的宿主会拒绝装载：
// host "some-host"
// min_host_version "1.2.0"

// 申请的权限集。宿主函数按权限「条件注册」：没申请 = 函数不存在，
// 脚本调用会得到 Function not found——按需申请，最小权限原则。
// 本模板给的是最小可用集，其余内置可选：menu/tray/panel/modal/page/hooks/storage/
// config/tasks/net/files；宿主自己的权限见它的 pluginkit-host.toml：
// - "commands"：注册全局命令（register_command），宿主经 call_command 路由；
// - "ui"：主动弹 toast / 请求重渲染（ui_toast / ui_refresh）。
permissions "commands" "ui"

// 申请了 "net" 才需要：出站 URL 白名单（glob），安装/启用界面展示给用户确认。
// net_urls "https://api.example.com/*"

author ""
description "@ID@（pluginkit-build new 脚手架）"
"#;

/// plugin.toml 模板（`pluginkit-build new --toml`）。`@ID@` / `@NAME@` 由
/// 生成时替换（rhai/toml 里含花括号，不用 format! 免转义）。
const TEMPLATE_TOML: &str = r#"# 插件清单（pluginkit-build new 生成）。字段与加载语义见 pluginkit 的 README。
id = "@ID@"
name = "@NAME@"
version = "0.1.0"
api_version = 1
# 入口脚本（相对本目录）。distribution 默认 source（.rhai 源码交付）；
# 源码不出作者机器的 grain 字节码分发见 `pluginkit-build grain` / `pack`。
entry = "main.rhai"
# 面向某个宿主的插件再写宿主在 pluginkit-host.toml 里声明的 id，别的宿主会拒绝装载：
# host = "some-host"
# min_host_version = "1.2.0"

# 申请的权限集。宿主函数按权限「条件注册」：没申请 = 函数不存在，
# 脚本调用会得到 Function not found——按需申请，最小权限原则。
# 本模板给的是最小可用集，其余内置可选：menu/tray/panel/modal/page/hooks/storage/
# config/tasks/net/files；宿主自己的权限见它的 pluginkit-host.toml：
# - "commands"：注册全局命令（register_command），宿主经 call_command 路由；
# - "ui"：主动弹 toast / 请求重渲染（ui_toast / ui_refresh）。
permissions = ["commands", "ui"]

# 申请了 "net" 才需要：出站 URL 白名单（glob），安装/启用界面展示给用户确认。
# net_urls = ["https://api.example.com/*"]

author = ""
description = "@ID@（pluginkit-build new 脚手架）"
"#;

/// 最小 main.rhai 模板。
const TEMPLATE_RHAI: &str = r#"// 最小插件示例（pluginkit-build new 生成）：注册一个命令 + 弹一条 toast。
// 宿主 API 按权限分组，见 pluginkit 的 README「脚本能用什么」。
// 要弹 toast，宿主得先注册界面回调（UiDelegate）；命令不依赖它。

// 每次激活时调用（加载、重新启用、热重载）：注册/订阅都写在这里。
fn plugin_init() {
    // 注册全局命令 "hello"，宿主把它路由到下面的 cmd_hello（权限: commands）。
    register_command("hello", "cmd_hello");
    // log_* 是常驻函数，无需任何权限。
    log_info("插件已就绪");
}

// 命令处理器：宿主触发命令 "hello" 时调用。
fn cmd_hello() {
    // ui_toast 需要 "ui" 权限（level: "ok" | "warn" | "error" | "info"）。
    ui_toast("ok", "hello from plugin");
}
"#;

/// 目录名 → 合法插件 id：大写转小写，其余非法字符压成 '-'，连续 '-' 合并、
/// 首尾 '-' 去除，超 64 字符截断（截断后残留的尾部 '-' 一并去掉）。
fn legalize_id(raw: &str) -> String {
    let mapped: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_' {
                c
            } else if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let mut collapsed = String::new();
    for c in mapped.chars() {
        if c == '-' && collapsed.ends_with('-') {
            continue;
        }
        collapsed.push(c);
    }
    let mut id: String = collapsed.trim_matches('-').chars().take(64).collect();
    while id.ends_with('-') {
        id.pop();
    }
    id
}

/// id 合法性（与 manifest::valid_id 同规则；那边是私有，这里复制一份）。
fn is_legal_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-' || c == '_')
}

/// 同级目录 id 冲突检查：脚手架常落在插件根目录（如 plugins/），与已有
/// 插件撞 id 会导致宿主按 id 卸载互相覆盖。宽松提取各
/// 清单的 id 行（解析失败不视为冲突）。
fn sibling_id_conflict(target: &Path, id: &str) -> Option<String> {
    let parent = target.parent()?;
    for entry in (std::fs::read_dir(parent).ok()?).flatten() {
        let path = entry.path();
        if path == target || !path.is_dir() {
            continue;
        }
        for file in pluginkit::MANIFEST_FILES {
            let Ok(src) = std::fs::read_to_string(path.join(file)) else {
                continue;
            };
            if src.lines().any(|line| manifest_line_id(line) == Some(id)) {
                return Some(path.display().to_string());
            }
        }
    }
    None
}

/// 清单文本里 `id` 行的值：`id = "x"`、`id "x"`、`id="x"` 都认。
fn manifest_line_id(line: &str) -> Option<&str> {
    let rest = line.trim().strip_prefix("id")?.trim_start();
    let rest = rest.strip_prefix('=').map_or(rest, str::trim_start);
    rest.strip_prefix('"')?.split('"').next()
}

fn cmd_new(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts_with(args, &["force", "toml"]);
    let dir_arg = positional.as_deref().ok_or("缺少 <dir> 参数")?;
    let dir = Path::new(dir_arg);
    let force = opts.iter().any(|(k, _)| k == "force");
    if dir.exists() && !force {
        return Err(format!(
            "目录已存在（不覆盖，--force 强制）: {}",
            dir.display()
        ));
    }
    let dir_name = dir
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or("目录名不是合法 UTF-8")?;

    // id 缺省取目录名做合法化；显式 --id 只校验不转写（合法化是给缺省用的，
    // 用户指定非法 id 直接报错更诚实）。
    let id = match opts
        .iter()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.as_str())
    {
        Some(given) => {
            if !is_legal_id(given) {
                return Err(format!(
                    "非法插件 id {given:?}（需小写字母/数字/-/_，≤64 字符）"
                ));
            }
            given.to_string()
        }
        None => {
            let legalized = legalize_id(dir_name);
            if legalized.is_empty() {
                return Err(format!(
                    "无法从目录名 {dir_name:?} 合法化出插件 id，请用 --id 指定"
                ));
            }
            legalized
        }
    };
    let name = opts
        .iter()
        .find(|(k, _)| k == "name")
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| dir_name.to_string());

    if !force && let Some(path) = sibling_id_conflict(dir, &id) {
        return Err(format!(
            "插件 id {id:?} 已被同级插件占用: {path}（--force 强制）"
        ));
    }

    std::fs::create_dir_all(dir).map_err(|e| format!("建目录失败: {e}"))?;
    // 缺省生成 KDL 清单；--toml 用兼容写法
    let (manifest_name, template) = if opts.iter().any(|(k, _)| k == "toml") {
        (pluginkit::MANIFEST_FILE, TEMPLATE_TOML)
    } else {
        (pluginkit::MANIFEST_KDL_FILE, TEMPLATE_KDL)
    };
    let manifest = template.replace("@ID@", &id).replace("@NAME@", &name);
    std::fs::write(dir.join(manifest_name), manifest)
        .map_err(|e| format!("写 {manifest_name} 失败: {e}"))?;
    std::fs::write(dir.join("main.rhai"), TEMPLATE_RHAI)
        .map_err(|e| format!("写 main.rhai 失败: {e}"))?;
    println!("OK: 脚手架已生成 → {}", dir.display());
    println!("  {manifest_name}（id={id}）+ main.rhai（最小命令示例）");
    println!("下一步:");
    println!("  pluginkit-build check {dir_arg}   # 装载前体检");
    println!("  pluginkit-build grain {dir_arg}   # grain 分发（可选）");
    Ok(())
}

// ---------------------------------------------------------------------------
// check：加载前静态体检
// ---------------------------------------------------------------------------

/// check 逐项报告：✓ 通过 / ⚠ 警告（启发式提示，不影响退出码）/ ✗ 失败
/// （任一 ✗ 使退出码非 0）。
#[derive(Default)]
struct CheckReport {
    errors: usize,
    warns: usize,
}

impl CheckReport {
    fn ok(&mut self, msg: &str) {
        println!("✓ {msg}");
    }
    fn warn(&mut self, msg: &str) {
        self.warns += 1;
        println!("⚠ {msg}");
    }
    fn fail(&mut self, msg: &str) {
        self.errors += 1;
        println!("✗ {msg}");
    }
    fn summary(&self) -> String {
        format!("check 结果: {} 项失败, {} 项警告", self.errors, self.warns)
    }
}

/// 「权限拼写」项的结论：一行 ✓ 概述，外加零到多行 ⚠（未知 / 疑似拼写错误）。
#[derive(Debug, PartialEq)]
struct PermissionSpelling {
    line: String,
    warnings: Vec<String>,
}

/// manifest 申请的权限逐项归类：内置 / 宿主登记 / 其他。有宿主描述文件时
/// 「其他」就是未知权限；没有时工具无从校验，如实说明而不当告警——内置
/// 表之外的权限本来由宿主定义。
fn spell_permissions(
    requested: &[String],
    descriptor: Option<&(PathBuf, HostDescriptor)>,
    extra_known: &[String],
) -> PermissionSpelling {
    let builtin: Vec<String> = pluginkit::capabilities::known_permissions()
        .map(str::to_string)
        .collect();
    let mut host: Vec<String> = extra_known.to_vec();
    if let Some((_, descriptor)) = descriptor {
        host.extend(
            descriptor
                .permissions
                .iter()
                .map(|permission| permission.name.clone()),
        );
    }
    let (mut n_builtin, mut n_host) = (0, 0);
    let mut rest: Vec<&str> = Vec::new();
    for permission in requested {
        if builtin.contains(permission) {
            n_builtin += 1;
        } else if host.contains(permission) {
            n_host += 1;
        } else {
            rest.push(permission.as_str());
        }
    }
    let total = requested.len();
    let known = n_builtin + n_host;

    let mut warnings = Vec::new();
    let line = match descriptor {
        Some((path, _)) if rest.is_empty() && n_host > 0 => format!(
            "权限拼写（{total} 项全部已知：{n_builtin} 项内置，{n_host} 项宿主登记，见 {}）",
            path.display()
        ),
        Some(_) if rest.is_empty() => format!("权限拼写（{total} 项全部已知）"),
        Some((path, _)) => {
            warnings.push(format!(
                "未知权限（内置表与宿主描述 {} 都不认识；写错 = 静默没申请，函数不存在）: {}",
                path.display(),
                rest.join(", ")
            ));
            format!(
                "权限拼写（{total} 项：{known} 项已知，{} 项未知）",
                rest.len()
            )
        }
        None if rest.is_empty() && n_host > 0 => {
            format!("权限拼写（{total} 项全部已知：{n_builtin} 项内置，{n_host} 项手工登记）")
        }
        None if rest.is_empty() => format!("权限拼写（{total} 项全部已知）"),
        None => format!(
            "权限拼写（{total} 项：{known} 项已知；{} 不是内置权限，没找到宿主描述文件，未校验——--host <{}> 可确切校验）",
            rest.join(", "),
            pluginkit::HOST_DESCRIPTOR_FILE
        ),
    };
    let mut candidates = builtin;
    candidates.extend(host);
    for permission in &rest {
        let typos = likely_typos(permission, &candidates);
        if !typos.is_empty() {
            let suggestions: Vec<String> = typos.iter().map(|typo| format!("{typo:?}")).collect();
            warnings.push(format!(
                "疑似拼写错误（启发式，误报可忽略）: {permission:?} → {}?",
                suggestions.join(" / ")
            ));
        }
    }
    PermissionSpelling { line, warnings }
}

/// `permission` 的疑似正确拼写：已知权限里与它只差一个编辑的（太短的
/// 名字不参与——`net`/`ui` 这类差一个字母就是另一个词）。
fn likely_typos(permission: &str, known: &[String]) -> Vec<String> {
    known
        .iter()
        .filter(|candidate| {
            candidate.as_str() != permission
                && candidate.chars().count() >= 4
                && edit_distance(permission, candidate) <= 1
        })
        .cloned()
        .collect()
}

/// 带相邻换位的编辑距离：`platfrom` ↔ `platform` 记 1（换位是最常见的
/// 一种手滑，纯 Levenshtein 要记 2）。
fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut two_rows_ago: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.iter().enumerate() {
        let mut current = vec![0; b.len() + 1];
        current[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let substitution = usize::from(ca != cb);
            current[j + 1] = (previous[j + 1] + 1)
                .min(current[j] + 1)
                .min(previous[j] + substitution);
            if i > 0 && j > 0 && *ca == b[j - 1] && a[i - 1] == *cb {
                current[j + 1] = current[j + 1].min(two_rows_ago[j - 1] + 1);
            }
        }
        two_rows_ago = previous;
        previous = current;
    }
    previous[b.len()]
}

/// 注册类宿主函数 → handler 名所在实参的下标（0 基；register_modal/
/// register_page 的第三参才是 handler，register_panel 的第二参，其余第二参）。
const REGISTER_FNS: &[(&str, usize)] = &[
    ("register_command", 1),
    ("register_menu", 1),
    ("register_context_menu", 1),
    ("register_tray_item", 1),
    ("register_hook", 1),
    ("register_panel", 1),
    ("register_modal", 2),
    ("register_page", 2),
];

/// 文本清洗（启发式扫描的预处理）：抹掉注释；（keep_strings=false 时）
/// 连字符串内容一起抹掉——注释里的函数名/URL（如 "https://"）不该当成调用。
/// 模板字符串 `` ` `` 视同引号；`${}` 插值内的代码会被一并抹掉（漏报可接受，
/// 明确是启发式）。keep_strings=true 保留字符串内容（register_* 实参提取用）。
fn strip_src(src: &str, keep_strings: bool) -> String {
    let chars: Vec<char> = src.chars().collect();
    let mut out = String::with_capacity(src.len());
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = quote {
            if c == '\\' {
                i += 2; // 跳过转义对（越界由循环条件兜住）
                continue;
            }
            if c == q {
                quote = None;
                if keep_strings {
                    out.push(c);
                }
                i += 1;
                continue;
            }
            if keep_strings {
                out.push(c);
            } else if c == '\n' {
                out.push(c); // 保留换行，肉眼对位不丢
            }
            i += 1;
            continue;
        }
        match c {
            '"' | '`' => {
                quote = Some(c);
                out.push(c);
            }
            '/' if chars.get(i + 1) == Some(&'/') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
                continue;
            }
            _ => out.push(c),
        }
        i += 1;
    }
    out
}

/// 词边界调用匹配：`name(` 且前一个字符不是标识符成分（防 storage_get 匹配
/// 到 storage_get_or 这类前缀误伤）。
fn text_contains_call(text: &str, name: &str) -> bool {
    let needle = format!("{name}(");
    let mut from = 0;
    while let Some(pos) = text[from..].find(&needle) {
        let abs = from + pos;
        let boundary = abs == 0
            || text[..abs]
                .chars()
                .next_back()
                .is_none_or(|c| !(c.is_alphanumeric() || c == '_'));
        if boundary {
            return true;
        }
        from = abs + 1;
    }
    false
}

/// 启发式权限扫描：源码里调用了能力表登记、但本插件未申请权限的宿主函数。
/// 文本级粗匹配（注释/字符串已剥离），误报可忽略。
fn scan_permission_issues(stripped: &str, requested: &HashSet<String>) -> Vec<String> {
    let mut issues = Vec::new();
    for cap in pluginkit::capabilities::CAPABILITIES {
        if requested.contains(cap.permission) {
            continue;
        }
        let hits: Vec<&str> = cap
            .functions
            .iter()
            .copied()
            .filter(|f| text_contains_call(stripped, f))
            .collect();
        if !hits.is_empty() {
            issues.push(format!(
                "调用 {hits:?} 需要 permissions 申请 {:?}（没申请 = 函数不存在）",
                cap.permission
            ));
        }
    }
    issues
}

/// 从调用区文本（含括号）里抽字符串字面量（双引号/反引号，处理转义）。
fn extract_string_literals(region: &str) -> Vec<String> {
    let chars: Vec<char> = region.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '"' || c == '`' {
            let q = c;
            let mut s = String::new();
            i += 1;
            while i < chars.len() {
                if chars[i] == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i] == q {
                    break;
                }
                s.push(chars[i]);
                i += 1;
            }
            out.push(s);
        }
        i += 1;
    }
    out
}

/// 从 `(` 起按括号配平取完整调用区（跳过字符串内的括号），返回 `)` 下标与
/// 区间文本。扫不到配平返回 None。
fn extract_call_region(chars: &[char], open: usize) -> Option<(usize, String)> {
    let mut depth = 0i32;
    let mut i = open;
    let mut in_str: Option<char> = None;
    while i < chars.len() {
        let c = chars[i];
        if let Some(q) = in_str {
            if c == '\\' {
                i += 2;
                continue;
            }
            if c == q {
                in_str = None;
            }
            i += 1;
            continue;
        }
        match c {
            '"' | '`' => in_str = Some(c),
            '(' => depth += 1,
            ')' => {
                depth -= 1;
                if depth == 0 {
                    return Some((i, chars[open..=i].iter().collect()));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// 启发式 register_* 校验：handler 位置（字符串字面量）在脚本里应有同名
/// 顶层 fn。运行期登记时就拒绝不存在的 handler，所以这是必然出错项。
/// handler 位置不是字符串字面量（变量、拼接）时无法判断，跳过。文本级粗匹配。
fn scan_register_issues(text: &str, defined: &HashSet<String>) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut issues = Vec::new();
    for (name, arg_idx) in REGISTER_FNS {
        let needle: Vec<char> = format!("{name}(").chars().collect();
        let mut i = 0;
        while i + needle.len() <= chars.len() {
            let hit = chars[i..i + needle.len()] == needle[..]
                && (i == 0 || !(chars[i - 1].is_alphanumeric() || chars[i - 1] == '_'));
            if !hit {
                i += 1;
                continue;
            }
            let open = i + needle.len() - 1;
            match extract_call_region(&chars, open) {
                Some((close, region)) => {
                    let lits = extract_string_literals(&region);
                    if lits.len() > *arg_idx && !defined.contains(&lits[*arg_idx]) {
                        issues.push(format!(
                            "{name} 的 handler {:?} 在脚本中无同名顶层 fn",
                            lits[*arg_idx]
                        ));
                    }
                    i = close + 1;
                    continue;
                }
                None => i += needle.len(),
            }
        }
    }
    issues
}

/// 某宿主函数全部调用点里第一个字符串字面量（`task_run("http", …)` 的
/// "http"）。`text` 须保留字符串内容、去掉注释（`strip_src(src, true)`）。
fn called_string_args(text: &str, name: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let needle: Vec<char> = name.chars().collect();
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut out = Vec::new();
    let mut i = 0;
    while i + needle.len() <= chars.len() {
        // 词边界：前后都不是标识符成分（防 storage_get 匹配到 storage_get_or）
        let hit = chars[i..i + needle.len()] == needle[..]
            && (i == 0 || !ident(chars[i - 1]))
            && !chars[i + needle.len()..].first().is_some_and(|c| ident(*c));
        if !hit {
            i += 1;
            continue;
        }
        // 函数名和括号之间可以有空白（`task_run ("cdn", …)`）
        let open = i + needle.len();
        let Some(open) = (open..chars.len()).find(|j| !chars[*j].is_whitespace()) else {
            break;
        };
        if chars[open] != '(' {
            i += needle.len();
            continue;
        }
        match extract_call_region(&chars, open) {
            Some((close, region)) => {
                if let Some(first) = extract_string_literals(&region).first() {
                    out.push(first.clone());
                }
                i = close + 1;
            }
            None => break,
        }
    }
    out
}

/// 按宿主描述文件校验脚本用到的宿主契约：`task_run` 的类型、`host_call`
/// 的处理器、hook 事件、`x_*` 节点。返回（是否必然出错, 说明）：任务类型
/// 和处理器写错运行期一定报错；hook 事件和 `x_*` 节点写错只是收不到事件
/// 或画出错误占位。宿主给任务类型或 `x_*` 节点声明了权限、而清单没申请
/// 该权限时同样必然出错（提交被拒、节点画占位）。
fn scan_contract_issues(
    text: &str,
    descriptor: &HostDescriptor,
    requested: &HashSet<String>,
) -> Vec<(bool, String)> {
    let mut issues: Vec<(bool, String)> = Vec::new();
    let tasks: Vec<&str> = descriptor.tasks.iter().map(|t| t.kind.as_str()).collect();
    let handlers: Vec<&str> = descriptor
        .handlers
        .iter()
        .map(|h| h.name.as_str())
        .collect();
    let mut events: Vec<&str> = pluginkit::builtin_hook_events()
        .map(|(name, _)| name)
        .collect();
    events.extend(descriptor.hook_events.iter().map(|e| e.name.as_str()));
    for kind in called_string_args(text, "task_run") {
        if !tasks.contains(&kind.as_str()) {
            issues.push((
                true,
                format!("task_run 的类型 {kind:?} 不在宿主声明的任务类型里（声明: {tasks:?}）"),
            ));
        } else if let Some(permission) = descriptor
            .tasks
            .iter()
            .find(|t| t.kind == kind)
            .and_then(|t| t.permission.as_deref())
            && !requested.contains(permission)
        {
            issues.push((
                true,
                format!("task_run 的类型 {kind:?} 需要 {permission:?} 权限，清单没申请"),
            ));
        }
    }
    for name in called_string_args(text, "host_call") {
        if !handlers.contains(&name.as_str()) {
            issues.push((
                true,
                format!("host_call 的处理器 {name:?} 不在宿主声明的处理器里（声明: {handlers:?}）"),
            ));
        }
    }
    // 扩展点种类：宿主在描述文件里声明了才校验。种类写错在运行期一定
    // 报错，但宿主也可能用代码登记、没写进描述文件，所以只是警告。
    if !descriptor.extension_kinds.is_empty() {
        let names: Vec<&str> = descriptor
            .extension_kinds
            .iter()
            .map(|k| k.name.as_str())
            .collect();
        for kind in called_string_args(text, "register_extension") {
            match descriptor.extension_kinds.iter().find(|k| k.name == kind) {
                None => issues.push((
                    false,
                    format!(
                        "register_extension 的种类 {kind:?} 不在宿主描述文件声明的种类里（声明: {names:?}）"
                    ),
                )),
                Some(decl) => {
                    let required = decl.permissions();
                    let missing: Vec<&String> = required
                        .iter()
                        .filter(|p| !requested.contains(*p))
                        .collect();
                    if !missing.is_empty() {
                        issues.push((
                            true,
                            format!(
                                "扩展点种类 {kind:?} 需要权限 {missing:?}，清单没申请"
                            ),
                        ));
                    }
                }
            }
        }
    }
    for event in called_string_args(text, "register_hook") {
        if !events.contains(&event.as_str()) {
            issues.push((
                false,
                format!("hook 事件 {event:?} 不在宿主声明的事件里（宿主可能永远不会触发它）"),
            ));
        } else if let Some(permission) = descriptor
            .hook_events
            .iter()
            .find(|e| e.name == event)
            .and_then(|e| e.permission.as_deref())
            && !requested.contains(permission)
        {
            issues.push((
                true,
                format!("hook 事件 {event:?} 需要 {permission:?} 权限，清单没申请"),
            ));
        }
    }
    for node in extract_string_literals(text)
        .into_iter()
        .filter(|s| s.starts_with("x_"))
    {
        match descriptor.ui_nodes.iter().find(|n| n.ty == node) {
            None => issues.push((
                false,
                format!("描述树里的 {node:?} 节点宿主没有声明（会画错误占位）"),
            )),
            Some(decl) if !decl.permission.is_empty() && !requested.contains(&decl.permission) => {
                issues.push((
                    true,
                    format!(
                        "描述树里的 {node:?} 节点需要 {:?} 权限，清单没申请（会画占位）",
                        decl.permission
                    ),
                ));
            }
            Some(_) => {}
        }
    }
    issues.sort();
    issues.dedup();
    issues
}

enum HostMismatchKind {
    /// 运行期一定拒绝。
    Certain(String),
    /// 描述文件没写 id / version，运行期只告警。
    Unverifiable(String),
}

/// 插件声明的宿主与描述文件差在哪；相符返回 None。插件没声明宿主时也
/// 返回 None。
fn host_mismatch(
    manifest: &PluginManifest,
    descriptor: &HostDescriptor,
) -> Option<HostMismatchKind> {
    let wanted = manifest.host.as_deref()?;
    match descriptor.id.as_deref() {
        Some(id) if id != wanted => {
            return Some(HostMismatchKind::Certain(format!("当前宿主是 {id:?}")));
        }
        None => {
            return Some(HostMismatchKind::Unverifiable(format!(
                "插件面向 {wanted:?}，宿主描述文件没写 id，运行期无法核对"
            )));
        }
        _ => {}
    }
    let min = manifest.min_host_version.as_deref()?;
    match descriptor
        .version
        .as_deref()
        .and_then(|version| pluginkit::manifest::compare_versions(version, min))
    {
        Some(std::cmp::Ordering::Greater | std::cmp::Ordering::Equal) => None,
        Some(std::cmp::Ordering::Less) => Some(HostMismatchKind::Certain(format!(
            "要求 {wanted} >= {min}，当前是 {}",
            descriptor.version.as_deref().unwrap_or_default()
        ))),
        None => Some(HostMismatchKind::Unverifiable(format!(
            "插件要求 {wanted} >= {min}，宿主描述文件没写 version，运行期无法核对"
        ))),
    }
}

fn cmd_check(args: &[String]) -> Result<(), String> {
    let (positional, opts) = parse_opts(args);
    let dir = Path::new(positional.as_deref().ok_or("缺少 plugin_dir 参数")?);
    println!("check: {}", dir.display());
    let mut rep = CheckReport::default();

    // -- manifest 解析（后续所有项的输入，失败即收尾）--
    let (manifest_path, manifest) = match pluginkit::manifest::read_dir_manifest(dir) {
        Ok(read) => read,
        Err(e) => {
            rep.fail(&format!("清单读取/解析失败: {e}"));
            return Err(rep.summary());
        }
    };
    let dist = match manifest.distribution {
        pluginkit::manifest::Distribution::Source => "source",
        pluginkit::manifest::Distribution::Grain => "grain",
    };
    rep.ok(&format!(
        "{} 解析（id={} v{}，api_version={}，{dist} 模式）",
        manifest_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(pluginkit::MANIFEST_FILE),
        manifest.id,
        manifest.version,
        manifest.api_version
    ));

    // -- 权限拼写：内置表 + 宿主描述文件（显式 --host，否则从插件目录
    //    向上找 pluginkit-host.toml）里的权限算已知。有描述文件时其余的
    //    就是未知权限；没有时非内置的权限工具无从校验，如实说明而不告警。
    //    两种情况都只警告不拒绝——与宿主加载期同语义。用到的描述文件路径
    //    写进输出：向上找到的那份未必是真宿主的，用户看得到才好判断--
    let descriptor: Option<(std::path::PathBuf, pluginkit::HostDescriptor)> =
        match opts.iter().find(|(k, _)| k == "host") {
            Some((_, path)) => {
                let path = Path::new(path);
                match std::fs::read_to_string(path)
                    .map_err(|e| format!("宿主描述文件 {} 读取失败: {e}", path.display()))
                    .and_then(|src| {
                        pluginkit::HostDescriptor::parse(&src)
                            .map_err(|e| format!("宿主描述文件 {} {e}", path.display()))
                    }) {
                    Ok(descriptor) => Some((path.to_path_buf(), descriptor)),
                    Err(e) => {
                        rep.fail(&e);
                        return Err(rep.summary());
                    }
                }
            }
            None => match pluginkit::HostDescriptor::discover(dir) {
                Ok(descriptor) => descriptor,
                Err(e) => {
                    rep.fail(&format!("宿主描述文件无效: {e}"));
                    return Err(rep.summary());
                }
            },
        };
    let extra_known: Vec<String> = opts
        .iter()
        .filter(|(k, _)| k == "known-permission")
        .flat_map(|(_, v)| v.split(','))
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    let spelling = spell_permissions(&manifest.permissions, descriptor.as_ref(), &extra_known);
    rep.ok(&spelling.line);
    for warning in &spelling.warnings {
        rep.warn(warning);
    }
    let requested = manifest.permission_set();

    // -- 面向的宿主：插件声明了 host / min_host_version 时，与宿主描述文件
    //    声明的 id / version 核对（运行期装载、安装都按它拒绝）--
    match (
        manifest.host.as_deref(),
        descriptor.as_ref().map(|(_, descriptor)| descriptor),
    ) {
        (None, _) => {}
        (Some(wanted), None) => {
            rep.ok(&format!(
                "宿主: 插件面向 {wanted:?}；没有宿主描述文件，未校验"
            ));
        }
        (Some(wanted), Some(descriptor)) => match host_mismatch(&manifest, descriptor) {
            None => rep.ok(&format!("宿主: 面向 {wanted:?}，与宿主描述文件一致")),
            Some(HostMismatchKind::Certain(why)) => {
                rep.fail(&format!("宿主: 插件面向 {wanted:?}，{why}"))
            }
            Some(HostMismatchKind::Unverifiable(why)) => rep.warn(&format!("宿主: {why}")),
        },
    }

    // -- 入口文件（source 模式必需；grain 模式源码可选，仅启发式扫描用）--
    let entry_path = dir.join(&manifest.entry);
    let entry_bytes = match std::fs::read(&entry_path) {
        Ok(b) => {
            rep.ok(&format!("入口 {} 存在（{} 字节）", manifest.entry, b.len()));
            Some(b)
        }
        Err(e) if manifest.distribution == pluginkit::manifest::Distribution::Source => {
            rep.fail(&format!("入口 {} 读取失败: {e}", entry_path.display()));
            return Err(rep.summary());
        }
        Err(_) => None,
    };

    // -- 编译（source）/ 产物可读性（grain）--
    // 编译引擎与热重载预检同限额（build_probe_engine）：防「初载通过、
    // 重载被拒」的限额口径不一致。
    let mut ast = None;
    match manifest.distribution {
        pluginkit::manifest::Distribution::Source => {
            let script =
                String::from_utf8_lossy(entry_bytes.as_deref().unwrap_or(&[])).into_owned();
            let engine = build_probe_engine(&SandboxPolicy::default());
            match engine.compile(&script) {
                Ok(a) => {
                    let n = a.iter_functions().count();
                    rep.ok(&format!("脚本编译通过（热重载预检同限额，{n} 个顶层 fn）"));
                    ast = Some(a);
                }
                Err(e) => {
                    rep.fail(&format!("脚本编译失败: {e}"));
                    return Err(rep.summary());
                }
            }
            // 已有函数表 sidecar 时与源码对账：过期 sidecar 会误导宿主
            // grain 模式的 has_fn（跳过可选回调）。rhai Program 不公开
            // 函数枚举 API，所以一致性只能在 source 侧（有 AST）验。
            let fns_path = dir.join(format!("{}.fns.json", manifest.entry));
            if fns_path.exists() {
                match sign::read_fn_table(dir, &manifest.entry) {
                    Ok(table) => {
                        let side: HashSet<(String, usize)> =
                            table.iter().map(|f| (f.name.clone(), f.argc)).collect();
                        let live: HashSet<(String, usize)> = ast
                            .as_ref()
                            .map(|a| {
                                a.iter_functions()
                                    .map(|f| (f.name.to_string(), f.params.len()))
                                    .collect()
                            })
                            .unwrap_or_default();
                        if side == live {
                            rep.ok(&format!(
                                "函数表 sidecar 与源码一致（{} 个函数）",
                                side.len()
                            ));
                        } else {
                            rep.warn("函数表 sidecar 与源码不一致（过期？重跑 pluginkit-build grain 刷新）");
                        }
                    }
                    Err(e) => rep.fail(&format!("函数表 sidecar 解析失败: {e}")),
                }
            }
        }
        pluginkit::manifest::Distribution::Grain => {
            // 产物按 `<entry>.rgrn` 约定派生；Program::read 内含字节码
            // 验证器 + ABI/Caps/格式版本校验（与宿主加载同一入口）。
            let artifact_path = dir.join(format!("{}.rgrn", manifest.entry));
            match std::fs::read(&artifact_path) {
                Ok(bytes) => match rhai::grain::Program::read(&bytes) {
                    Ok(_) => rep.ok(&format!(
                        "grain 产物 {} 可读（{} 字节，验证器通过）",
                        artifact_path.display(),
                        bytes.len()
                    )),
                    Err(e) => {
                        rep.fail(&format!("grain 产物加载失败: {e}"));
                        return Err(rep.summary());
                    }
                },
                Err(e) => {
                    rep.fail(&format!("grain 产物 {} 缺失: {e}", artifact_path.display()));
                    return Err(rep.summary());
                }
            }
            match sign::read_fn_table(dir, &manifest.entry) {
                Ok(table) => rep.ok(&format!("函数表 sidecar（{} 个函数）", table.len())),
                Err(e) => {
                    rep.fail(&format!("函数表 sidecar: {e}"));
                    return Err(rep.summary());
                }
            }
        }
    }

    // -- 签名文件：宿主对安装包强制验签，本地开发目录默认也要签名（开发
    //    开关可豁免）。这里只查有无与格式——是否「可信」取决于宿主的公钥表，
    //    没有公钥表无从判定 --
    let sig_file = sign::SIG_FILE;
    let sig_path = dir.join(sig_file);
    match std::fs::read_to_string(&sig_path) {
        Ok(text) => {
            let tokens: Vec<&str> = text.split_whitespace().collect();
            match tokens.as_slice() {
                [sig_hex, signer_hex]
                    if sign::parse_hex(sig_hex).is_ok_and(|b| b.len() == 64)
                        && sign::parse_hex(signer_hex).is_ok_and(|b| b.len() == 32) =>
                {
                    rep.ok(&format!(
                        "{sig_file} 存在（签发公钥 {signer_hex}；是否可信由宿主公钥表决定）"
                    ));
                }
                [sig_hex] if sign::parse_hex(sig_hex).is_ok_and(|b| b.len() == 64) => {
                    rep.warn(&format!(
                        "{sig_file} 是旧格式（只有签名、不带签发公钥）：仍可验，但验不过时宿主分不清「被改动」还是「非可信签发者」——重新 sign 一次"
                    ));
                }
                _ => rep.fail(&format!(
                    "{} 内容不是「签名 hex [签发公钥 hex]」",
                    sig_path.display()
                )),
            }
        }
        Err(_) => rep.warn(&format!(
            "未签名（缺 {sig_file}）：宿主安装入口强制验签，这个目录打的包装不上——pluginkit-build sign <dir> --key-file <seed 文件>"
        )),
    }

    // -- net_urls 复验：manifest.parse 已含格式校验（validate），这里
    //    只给一行友好输出，让作者看见清单内容 --
    if manifest.net_urls.is_empty() {
        rep.ok("net_urls（无网络出站声明）");
    } else {
        let shown: Vec<&str> = manifest
            .net_urls
            .iter()
            .map(String::as_str)
            .take(3)
            .collect();
        let more = if manifest.net_urls.len() > 3 {
            " …"
        } else {
            ""
        };
        rep.ok(&format!(
            "net_urls（{} 条声明，格式合法）: {}{more}",
            manifest.net_urls.len(),
            shown.join(", ")
        ));
    }

    // -- 启发式文本扫描（需要源码文本；grain 模式仅当本地源码还在——
    //    作者机器上是常态，纯分发目录则跳过）--
    let source_text = entry_bytes
        .as_deref()
        .and_then(|b| std::str::from_utf8(b).ok().map(str::to_owned));
    match (&source_text, manifest.distribution) {
        (Some(src), _) => {
            // 「已定义顶层 fn」集合：source 用 AST；grain 模式无 AST，
            // 用 sidecar 函数表（它就是宿主 has_fn 的数据源）。
            let defined: HashSet<String> = match &ast {
                Some(a) => a.iter_functions().map(|f| f.name.to_string()).collect(),
                None => sign::read_fn_table(dir, &manifest.entry)
                    .map(|t| t.into_iter().map(|f| f.name).collect())
                    .unwrap_or_default(),
            };
            // 权限调用扫描：注释与字符串内容都已剥离（bbs-browser 头部
            // 注释里满是 task_run/storage_set 字样，不剥离全是误报）。
            let perm_issues = scan_permission_issues(&strip_src(src, false), &requested);
            if perm_issues.is_empty() {
                rep.ok("权限调用扫描（启发式）: 未发现未申请权限的宿主函数调用");
            } else {
                for issue in perm_issues {
                    rep.warn(&format!("权限调用扫描（启发式，误报可忽略）: {issue}"));
                }
            }
            // register_* handler 对账：注册的第二参应在脚本里有同名顶层 fn。
            let reg_issues = scan_register_issues(&strip_src(src, true), &defined);
            if reg_issues.is_empty() {
                rep.ok("register_* handler 校验（启发式）: 均指向已定义的顶层 fn");
            } else {
                for issue in reg_issues {
                    rep.fail(&format!("register_* handler 校验: {issue}（登记时会报错）"));
                }
            }
            // -- 宿主契约：task_run 类型 / host_call 处理器 / hook 事件 /
            //    x_* 节点。没有宿主描述文件时无从校验，如实说明--
            match &descriptor {
                Some((_, d)) => {
                    let contract = scan_contract_issues(&strip_src(src, true), d, &requested);
                    let mut hard = 0;
                    for (is_error, issue) in &contract {
                        if *is_error {
                            hard += 1;
                            rep.fail(&format!("宿主契约: {issue}"));
                        } else {
                            rep.warn(&format!("宿主契约: {issue}"));
                        }
                    }
                    if hard == 0 {
                        rep.ok("宿主契约: task_run / host_call 调用均在宿主声明内");
                    }
                    if contract.iter().all(|(is_error, _)| *is_error) {
                        rep.ok("宿主契约: hook 事件与 x_* 节点均在宿主声明内");
                    }
                }
                None => rep.ok(
                    "宿主契约（跳过：没有宿主描述文件，任务类型 / host_call / hook 事件 / x_* 节点未校验）",
                ),
            }
        }
        (None, pluginkit::manifest::Distribution::Grain) => {
            rep.ok("文本启发式（跳过：grain 模式无本地源码，产物已过验证器）");
        }
        (None, _) => {}
    }

    if rep.errors > 0 {
        return Err(rep.summary());
    }
    println!("{}", rep.summary());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn perms(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn descriptor(path: &str, names: &[&str]) -> (PathBuf, HostDescriptor) {
        let src: String = names
            .iter()
            .map(|name| format!("[[permissions]]\nname = \"{name}\"\n"))
            .collect();
        (PathBuf::from(path), HostDescriptor::parse(&src).unwrap())
    }

    const DESCRIPTOR: &str = r#"
[[tasks]]
kind = "http"

[[tasks]]
kind = "launch"
permission = "library"

[[hook_events]]
name = "game_started"

[[hook_events]]
name = "session_started"
permission = "library"

[[handlers]]
name = "library_selected"
permission = "library"

[[ui_nodes]]
type = "x_game_canvas"
permission = "chrome"
"#;

    fn requested(names: &[&str]) -> HashSet<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn extension_kinds_are_checked_against_the_descriptor() {
        let descriptor = HostDescriptor::parse(
            r#"
[[extension_kinds]]
name = "route"
permissions = ["library", "ui"]

[[extension_kinds]]
name = "tool"
permission = "commands"
opts_schema = { type = "object", properties = { size = { type = "integer" } } }
"#,
        )
        .unwrap();
        assert_eq!(descriptor.extension_kinds[1].permissions(), ["commands"]);
        let script = r#"
    fn a() { register_extension("route", "games", "f", #{}); }
    fn b() { register_extension("tool", "t", "f", #{ size: 3 }); }
    fn c() { register_extension("nope", "x", "f", #{}); }
    fn d() { unregister_extension("route", "games"); }
"#;
        let mut issues = scan_contract_issues(script, &descriptor, &requested(&["commands"]));
        issues.sort();
        assert_eq!(
            issues,
            [
                (false, "register_extension 的种类 \"nope\" 不在宿主描述文件声明的种类里（声明: [\"route\", \"tool\"]）".to_string()),
                (true, "扩展点种类 \"route\" 需要权限 [\"library\", \"ui\"]，清单没申请".to_string()),
            ]
        );
        // 清单都申请了就只剩写错的那一条
        let issues = scan_contract_issues(
            script,
            &descriptor,
            &requested(&["commands", "library", "ui"]),
        );
        assert_eq!(issues.len(), 1);
        assert!(!issues[0].0);
    }

    #[test]
    fn called_string_args_takes_first_literal_of_each_call() {
        let text = strip_src(
            r#"
                // task_run("commented", #{})
                fn a() { task_run("http", #{ url: "x(" }); }
                fn b() { task_run ("cdn", #{}, "tag"); my_task_run("nope", #{}); }
                fn c() { host_call("library_selected", #{ name: "task_run(\"x\")" }); }
            "#,
            true,
        );
        assert_eq!(called_string_args(&text, "task_run"), ["http", "cdn"]);
        assert_eq!(called_string_args(&text, "host_call"), ["library_selected"]);
        assert!(called_string_args(&text, "nope").is_empty());
    }

    #[test]
    fn contract_issues_split_certain_errors_from_soft_ones() {
        let d = HostDescriptor::parse(DESCRIPTOR).unwrap();
        let ok = r#"
            fn a() { task_run("http", #{}); }
            fn b() { host_call("library_selected", #{}); }
            fn init() { register_hook("game_started", "on"); register_hook("ui_event", "ui"); }
            fn tree() { #{ type: "x_game_canvas", id: "c" }; }
        "#;
        assert!(scan_contract_issues(&strip_src(ok, true), &d, &requested(&["chrome"])).is_empty());
        // 宿主给 x_* 节点声明了权限、清单没申请：必然画出占位
        let ungranted = scan_contract_issues(&strip_src(ok, true), &d, &requested(&[]));
        assert!(
            ungranted
                .iter()
                .any(|(e, m)| *e && m.contains(r#""x_game_canvas" 节点需要 "chrome" 权限"#))
        );

        let bad = r#"
            fn a() { task_run("cdn", #{}); task_run("cdn", #{}); }
            fn b() { host_call("nope", #{}); }
            fn init() { register_hook("game_startedd", "on"); }
            fn tree() { #{ type: "x_ghost", id: "g" }; }
        "#;
        let issues = scan_contract_issues(&strip_src(bad, true), &d, &requested(&[]));
        let hard: Vec<&str> = issues
            .iter()
            .filter(|(e, _)| *e)
            .map(|(_, m)| m.as_str())
            .collect();
        assert_eq!(hard.len(), 2, "cdn 重复调用只报一次: {hard:?}");
        assert!(hard.iter().any(|m| m.contains(r#""cdn""#)));
        assert!(hard.iter().any(|m| m.contains("不在宿主声明的任务类型里")));
        assert!(hard.iter().any(|m| m.contains(r#""nope""#)));
        let soft: Vec<&str> = issues
            .iter()
            .filter(|(e, _)| !*e)
            .map(|(_, m)| m.as_str())
            .collect();
        assert_eq!(soft.len(), 2, "{soft:?}");
        assert!(soft.iter().any(|m| m.contains("game_startedd")));
        assert!(soft.iter().any(|m| m.contains("x_ghost")));
    }

    #[test]
    fn host_mismatch_separates_certain_refusals_from_unverifiable_ones() {
        let host = HostDescriptor::parse("id = \"anyemu\"\nversion = \"0.4.2\"\n").unwrap();
        let plugin = |host: Option<&str>, min: Option<&str>| PluginManifest {
            host: host.map(str::to_string),
            min_host_version: min.map(str::to_string),
            ..PluginManifest::default()
        };
        assert!(host_mismatch(&plugin(None, None), &host).is_none());
        assert!(host_mismatch(&plugin(Some("anyemu"), Some("0.4.2")), &host).is_none());
        assert!(matches!(
            host_mismatch(&plugin(Some("other"), None), &host),
            Some(HostMismatchKind::Certain(_))
        ));
        assert!(matches!(
            host_mismatch(&plugin(Some("anyemu"), Some("0.4.3")), &host),
            Some(HostMismatchKind::Certain(_))
        ));
        // 描述文件没写 id / version：运行期只告警
        let bare = HostDescriptor::default();
        assert!(matches!(
            host_mismatch(&plugin(Some("anyemu"), None), &bare),
            Some(HostMismatchKind::Unverifiable(_))
        ));
    }

    #[test]
    fn hook_event_permission_is_a_certain_error() {
        let d = HostDescriptor::parse(DESCRIPTOR).unwrap();
        let text = strip_src(
            r#"fn init() { register_hook("session_started", "on"); }"#,
            true,
        );
        let issues = scan_contract_issues(&text, &d, &requested(&["hooks"]));
        assert_eq!(
            issues,
            [(
                true,
                "hook 事件 \"session_started\" 需要 \"library\" 权限，清单没申请".to_string()
            )]
        );
        assert!(scan_contract_issues(&text, &d, &requested(&["hooks", "library"])).is_empty());
    }

    #[test]
    fn task_kind_permission_is_a_certain_error() {
        let d = HostDescriptor::parse(DESCRIPTOR).unwrap();
        let text = strip_src(r#"fn a() { task_run("launch", #{}); }"#, true);
        let denied = scan_contract_issues(&text, &d, &requested(&["tasks"]));
        assert!(
            denied
                .iter()
                .any(|(e, m)| *e && m.contains(r#""launch" 需要 "library" 权限"#))
        );
        assert!(scan_contract_issues(&text, &d, &requested(&["library"])).is_empty());
    }

    #[test]
    fn register_scan_checks_the_handler_position_of_each_register_fn() {
        let defined: HashSet<String> = ["go".to_string(), "render".to_string()]
            .into_iter()
            .collect();
        let good = r#"
            const PANEL = register_panel("main", "render", "right");
            fn init() { register_command("go", "go"); register_menu("工具/清理", "go"); }
        "#;
        assert!(scan_register_issues(&strip_src(good, true), &defined).is_empty());
        // handler 位置的字面量没有同名 fn；注释里的登记不算
        let bad = r#"
            // register_command("x", "nope");
            fn init() {
                register_command("a", "gone");
                register_modal("m", "标题", "opener");
                register_hook("startup", fn_var);
            }
        "#;
        let issues = scan_register_issues(&strip_src(bad, true), &defined);
        assert_eq!(issues.len(), 2, "{issues:?}");
        assert!(issues[0].contains("register_command") && issues[0].contains(r#""gone""#));
        assert!(issues[1].contains("register_modal") && issues[1].contains(r#""opener""#));
    }

    #[test]
    fn edit_distance_counts_adjacent_transposition_as_one() {
        assert_eq!(edit_distance("platfrom", "platform"), 1);
        assert_eq!(edit_distance("stoarge", "storage"), 1);
        assert_eq!(edit_distance("storage", "storage"), 0);
        assert_eq!(edit_distance("", "ab"), 2);
        assert!(edit_distance("install", "platform") > 1);
    }

    #[test]
    fn manifest_line_id_reads_both_syntaxes() {
        assert_eq!(manifest_line_id("id = \"cli-demo\""), Some("cli-demo"));
        assert_eq!(manifest_line_id("id \"cli-demo\" # 注释"), Some("cli-demo"));
        assert_eq!(manifest_line_id("id=\"cli-demo\""), Some("cli-demo"));
        assert_eq!(manifest_line_id("description \"my id\""), None);
        assert_eq!(manifest_line_id("idx = \"a\""), None);
    }

    #[test]
    fn new_scaffolds_kdl_by_default_and_toml_on_request() {
        let tmp = tempfile::tempdir().unwrap();
        let arg = |dir: &Path| dir.to_string_lossy().into_owned();

        let kdl = tmp.path().join("kdl-plugin");
        cmd_new(&[arg(&kdl)]).unwrap();
        let (_, manifest) = pluginkit::manifest::read_dir_manifest(&kdl).unwrap();
        assert_eq!(manifest.id, "kdl-plugin");
        assert_eq!(manifest.name, "kdl-plugin");
        assert!(kdl.join("main.rhai").is_file());
        assert!(!kdl.join(pluginkit::MANIFEST_FILE).exists());

        let toml = tmp.path().join("toml-plugin");
        cmd_new(&[arg(&toml), "--toml".into()]).unwrap();
        assert!(toml.join(pluginkit::MANIFEST_FILE).is_file());
        assert!(!toml.join(pluginkit::MANIFEST_KDL_FILE).exists());
        assert_eq!(
            pluginkit::manifest::read_dir_manifest(&toml).unwrap().1.id,
            "toml-plugin"
        );
    }

    #[test]
    fn spelling_with_host_descriptor_is_exact() {
        let host = descriptor(
            "docs/plugin-system/pluginkit-host.toml",
            &["platform", "install"],
        );
        // 宿主登记的权限：通过，并说明来源
        let spelling = spell_permissions(&perms(&["ui", "platform", "install"]), Some(&host), &[]);
        assert!(spelling.warnings.is_empty(), "{spelling:?}");
        assert_eq!(
            spelling.line,
            "权限拼写（3 项全部已知：1 项内置，2 项宿主登记，见 docs/plugin-system/pluginkit-host.toml）"
        );
        // 全是内置权限时不提描述文件（与旧输出一致）
        let spelling = spell_permissions(&perms(&["ui"]), Some(&host), &[]);
        assert_eq!(spelling.line, "权限拼写（1 项全部已知）");

        // 描述文件也不认识的才是未知权限，并提示最接近的拼写
        let spelling = spell_permissions(&perms(&["platfrom", "stoarge"]), Some(&host), &[]);
        assert!(spelling.warnings[0].contains("未知权限"), "{spelling:?}");
        assert!(spelling.warnings[0].contains("platfrom, stoarge"));
        assert!(
            spelling.warnings[1..]
                .iter()
                .any(|w| w.contains("\"platfrom\" → \"platform\"?"))
        );
        assert!(
            spelling.warnings[1..]
                .iter()
                .any(|w| w.contains("\"stoarge\" → \"storage\"?"))
        );
    }

    #[test]
    fn spelling_without_descriptor_says_so_instead_of_warning() {
        // 非内置权限：如实说「未校验」，不当告警
        let spelling = spell_permissions(&perms(&["ui", "platform"]), None, &[]);
        assert!(spelling.warnings.is_empty(), "{spelling:?}");
        assert!(spelling.line.contains("1 项已知"), "{}", spelling.line);
        assert!(spelling.line.contains("platform 不是内置权限"));
        assert!(spelling.line.contains("--host"));
        // 内置权限的拼写错误仍然抓得住
        let spelling = spell_permissions(&perms(&["stoarge"]), None, &[]);
        assert_eq!(
            spelling.warnings,
            ["疑似拼写错误（启发式，误报可忽略）: \"stoarge\" → \"storage\"?"]
        );
        // --known-permission 临时补登记
        let spelling = spell_permissions(&perms(&["platform"]), None, &["platform".into()]);
        assert!(spelling.warnings.is_empty());
        assert_eq!(
            spelling.line,
            "权限拼写（1 项全部已知：0 项内置，1 项手工登记）"
        );
    }

    // ---- run ----

    fn write_plugin_dir(dir: &Path, script: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("plugin.kdl"),
            "id \"cli-demo\"\nname \"CLI Demo\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("main.rhai"), script).unwrap();
    }

    #[test]
    fn run_loads_calls_a_function_and_prints_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/cli-demo");
        write_plugin_dir(
            &dir,
            r#"let count = 1;
fn bump(n) { count += n; log_info("count = " + count); count; }
"#,
        );
        let arg = dir.to_string_lossy().to_string();
        // 没有宿主描述文件、没找到时不提
        let out = run(std::slice::from_ref(&arg)).unwrap();
        assert_eq!(out[0], "已加载 cli-demo v0.1.0（权限: （无））");
        let out = run(&[arg.clone(), "--call".into(), "bump".into(), "40".into()]).unwrap();
        assert_eq!(out[1], "bump = 41");
        assert!(out[3].contains("count = 41"), "{out:?}");
        // 参数个数不对：rhai 按签名找不到函数，错误和日志一起报出来
        let err = run(&[
            arg.clone(),
            "--call".into(),
            "bump".into(),
            "1".into(),
            "2".into(),
        ])
        .unwrap_err();
        assert!(err.contains("调用 bump 失败"), "{err}");

        // 向上的宿主描述文件被找到并登记：宿主自己的权限不再告警
        std::fs::write(
            tmp.path().join("pluginkit-host.toml"),
            "[[permissions]]\nname = \"platform\"\n",
        )
        .unwrap();
        std::fs::write(
            dir.join("plugin.kdl"),
            "id \"cli-demo\"\nname \"CLI Demo\"\npermissions \"platform\"\n",
        )
        .unwrap();
        let out = run(std::slice::from_ref(&arg)).unwrap();
        assert!(out[0].starts_with("宿主描述: "), "{out:?}");
        assert!(!out.iter().any(|l| l.contains("未知权限")), "{out:?}");
        // --host 指定的描述文件优先
        let out = run(&[
            arg.clone(),
            "--host".into(),
            tmp.path()
                .join("pluginkit-host.toml")
                .to_string_lossy()
                .to_string(),
        ])
        .unwrap();
        assert!(out[0].starts_with("宿主描述: "));
    }

    #[test]
    fn run_reports_load_and_call_failures_after_printing_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cli-demo");
        write_plugin_dir(
            &dir,
            "fn plugin_init() { log_error(\"boom\"); throw \"init 失败\"; }",
        );
        let arg = dir.to_string_lossy().to_string();
        let err = run(std::slice::from_ref(&arg)).unwrap_err();
        assert!(err.contains("init 失败"), "{err}");
        assert!(
            err.contains("[Error] boom"),
            "失败时日志跟着错误出去: {err}"
        );
        // 签名策略：装载失败时 main 只打印错误，日志拿不到，所以 run 在错误里带上日志
        write_plugin_dir(&dir, "fn bump() { 1; }");
        assert!(
            run(&[
                arg.clone(),
                "--call".into(),
                "bump".into(),
                "not json".into()
            ])
            .unwrap_err()
            .contains("不是合法 JSON")
        );
        assert!(
            run(&[arg.clone(), "--call".into(), "nope".into()])
                .unwrap_err()
                .contains("调用 nope 失败")
        );
        assert!(
            run(&[arg.clone(), "--nope".into()])
                .unwrap_err()
                .contains("不认识的参数")
        );
        assert!(run(&[]).unwrap_err().contains("缺少 <plugin_dir>"));
        assert!(
            run(&["--host".into()])
                .unwrap_err()
                .contains("要跟文件路径")
        );
        assert!(
            run(&[arg, "--call".into()])
                .unwrap_err()
                .contains("要跟函数名")
        );
    }

    // ---- install / list ----

    fn zip_bytes(entries: &[(&str, &str)]) -> Vec<u8> {
        let mut w = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in entries {
            w.start_file(*name, opts).unwrap();
            std::io::Write::write_all(&mut w, content.as_bytes()).unwrap();
        }
        w.finish().unwrap().into_inner()
    }

    const PLUGIN_TOML: &str = "id = \"cli-demo\"\nname = \"CLI Demo\"\nversion = \"0.1.0\"\napi_version = 1\npermissions = [\"commands\"]\n";
    const PLUGIN_TOML_V2: &str = "id = \"cli-demo\"\nname = \"CLI Demo\"\nversion = \"0.2.0\"\napi_version = 1\npermissions = [\"commands\", \"storage\"]\nnet_urls = [\"https://api.example.com/*\"]\n";
    const SCRIPT: &str =
        "fn plugin_init() { register_command(\"hi\", \"say_hi\"); }\nfn say_hi() { \"你好\"; }\n";

    fn write_plugin_zip(dir: &Path, name: &str, manifest: &str) -> Vec<String> {
        let zip = dir.join(name);
        std::fs::write(
            &zip,
            zip_bytes(&[("plugin.toml", manifest), ("main.rhai", SCRIPT)]),
        )
        .unwrap();
        install(&[
            zip.to_string_lossy().to_string(),
            "--root".into(),
            dir.join("plugins").to_string_lossy().to_string(),
        ])
        .unwrap()
    }

    #[test]
    fn install_places_the_plugin_without_loading_and_lists_what_it_asks_for() {
        let tmp = tempfile::tempdir().unwrap();
        let out = write_plugin_zip(tmp.path(), "v1.zip", PLUGIN_TOML);
        assert_eq!(out[0], "已安装 cli-demo v0.1.0（未装载）");
        assert_eq!(out[1], "申请的权限: commands");
        assert!(tmp.path().join("plugins/cli-demo/main.rhai").exists());
    }

    #[test]
    fn install_reports_what_an_upgrade_adds() {
        let tmp = tempfile::tempdir().unwrap();
        write_plugin_zip(tmp.path(), "v1.zip", PLUGIN_TOML);
        let out = write_plugin_zip(tmp.path(), "v2.zip", PLUGIN_TOML_V2);
        assert_eq!(out[0], "已安装 cli-demo v0.2.0（未装载）");
        assert_eq!(out[1], "覆盖安装，新版本比旧版本多要了:");
        assert_eq!(out[2], "  + 权限 storage");
        assert_eq!(out[3], "  + 出站地址 https://api.example.com/*");
        // 同一个包再装一次：没有新增
        let out = write_plugin_zip(tmp.path(), "v2-again.zip", PLUGIN_TOML_V2);
        assert_eq!(out[1], "覆盖安装，新版本没有多要权限或出站地址");
    }

    #[test]
    fn install_rejects_signed_without_a_key_and_bad_keys() {
        let tmp = tempfile::tempdir().unwrap();
        let zip = tmp.path().join("v1.zip");
        std::fs::write(
            &zip,
            zip_bytes(&[("plugin.toml", PLUGIN_TOML), ("main.rhai", SCRIPT)]),
        )
        .unwrap();
        let zip = zip.to_string_lossy().to_string();
        let root = tmp.path().join("plugins").to_string_lossy().to_string();
        let err = install(&[
            zip.clone(),
            "--root".into(),
            root.clone(),
            "--signed".into(),
        ])
        .unwrap_err();
        assert!(err.contains("--trusted-key"), "{err}");
        let err = install(&[
            zip,
            "--root".into(),
            root,
            "--trusted-key".into(),
            "not-hex".into(),
        ])
        .unwrap_err();
        assert!(err.contains("公钥 hex"), "{err}");
    }

    #[test]
    fn list_shows_version_distribution_and_signature_state() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugins");
        write_plugin_zip(tmp.path(), "unsigned.zip", PLUGIN_TOML);
        let out = list(&[root.to_string_lossy().to_string()]).unwrap();
        assert_eq!(out.len(), 1, "{out:?}");
        assert!(out[0].starts_with("cli-demo"), "{}", out[0]);
        assert!(out[0].contains(" v0.1.0"), "{}", out[0]);
        assert!(
            out[0].contains("source CLI Demo（签名: 未签名）"),
            "{}",
            out[0]
        );

        // 签过的插件：没给公钥时看得出签发者；给了可信公钥才判有效
        let dir = root.join("cli-demo");
        let seed = sign::parse_key32(&"11".repeat(32)).unwrap();
        let pubkey = sign::sign_dir(&dir, &seed).unwrap();
        let out = list(&[root.to_string_lossy().to_string()]).unwrap();
        assert!(
            out[0].contains(&format!("签名: 已签名，签发公钥 {pubkey}")),
            "{}",
            out[0]
        );
        let out = list(&[
            root.to_string_lossy().to_string(),
            "--trusted-key".into(),
            pubkey.clone(),
        ])
        .unwrap();
        assert!(out[0].contains("签名: 有效"), "{}", out[0]);
        let other = sign::to_hex(&sign::parse_key32(&"22".repeat(32)).unwrap());
        let out = list(&[
            root.to_string_lossy().to_string(),
            "--trusted-key".into(),
            other,
        ])
        .unwrap();
        assert!(out[0].contains("签发者不可信"), "{}", out[0]);

        // 空目录、不存在的目录
        assert_eq!(
            list(&[tmp.path().join("empty").to_string_lossy().to_string()]).unwrap_err(),
            format!("目录不存在: {}", tmp.path().join("empty").display())
        );
    }
}
