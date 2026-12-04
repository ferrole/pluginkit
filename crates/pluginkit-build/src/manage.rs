//! 安装、列出和试运行插件。

use std::path::{Path, PathBuf};

use pluginkit::install::InstallOptions;
use pluginkit::sign::{self, SignatureStatus};
use pluginkit::{
    BreakerConfig, HostDescriptor, PermissionDiff, PluginHost, PluginManifest, SandboxPolicy,
    permission_diff,
};

/// `install` 的参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InstallRequest {
    /// 信任的签发公钥（32 字节的 hex）。
    pub trusted_keys: Vec<String>,
    /// 强制验签：包没有签名、或签发者不在 `trusted_keys` 里都拒绝。
    pub require_signature: bool,
}

/// `install` 的结果。
#[derive(Debug, Clone, PartialEq)]
pub struct InstallOutcome {
    /// 落盘后的清单。
    pub manifest: PluginManifest,
    /// 覆盖安装时新旧清单的差异；首次安装为 None。
    pub change: Option<PermissionDiff>,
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

/// 只校验、落盘，不装载：这里没有宿主能力（界面、任务执行器、授权集），
/// 装载的结果不代表插件在宿主里的表现。
pub fn install(zip: &Path, root: &Path, request: InstallRequest) -> Result<InstallOutcome, String> {
    let InstallRequest {
        trusted_keys,
        require_signature,
    } = request;
    // 新版本落盘后旧清单就没了：比对权限要先记下来
    let before = installed(root);
    let policy = SandboxPolicy {
        trusted_signing_keys: trusted_keys,
        ..SandboxPolicy::default()
    };
    let host = PluginHost::new(policy, BreakerConfig::default());
    let id = host
        .install_zip_with(
            zip,
            root,
            InstallOptions {
                require_signature,
                load: false,
            },
        )
        .map_err(|e| format!("{e}"))?;
    let new = installed(root)
        .into_iter()
        .find(|(_, m)| m.id == id)
        .map(|(_, m)| m)
        .ok_or("落盘后读不到清单")?;
    let change = before
        .iter()
        .find(|(_, m)| m.id == id)
        .map(|(_, old)| permission_diff(old, &new));
    Ok(InstallOutcome {
        manifest: new,
        change,
    })
}

/// 插件根目录下的一个已安装插件。
#[derive(Debug, Clone)]
pub struct InstalledPlugin {
    /// 插件目录。
    pub dir: PathBuf,
    pub manifest: PluginManifest,
    /// 按调用方给的可信公钥验签的结果。
    pub signature: SignatureStatus,
}

/// 列出 `plugins_root` 下已安装的插件和签名状态，按目录名排序，不装载。
pub fn list_installed(
    root: &Path,
    trusted_keys: &[String],
) -> Result<Vec<InstalledPlugin>, String> {
    if !root.is_dir() {
        return Err(format!("目录不存在: {}", root.display()));
    }
    Ok(installed(root)
        .into_iter()
        .map(|(dir, manifest)| InstalledPlugin {
            signature: sign::verify_dir(&dir, trusted_keys),
            dir,
            manifest,
        })
        .collect())
}

/// `run` 里可选的一次函数调用。
#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    /// 插件函数名。
    pub function: String,
    /// 实参。
    pub args: Vec<serde_json::Value>,
}

/// `run` 的结果。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RunOutcome {
    /// 用到的宿主描述文件、装载结果、调用结果和插件日志，按产出顺序。
    pub lines: Vec<String>,
    /// 装载或调用失败的原因。
    pub error: Option<String>,
}

/// 装载插件目录，可选调一个插件函数。`host_file` 为 None 时从插件目录向上
/// 找宿主描述文件，找到就一并登记（宿主自己的权限算已知）。
pub fn run(dir: &Path, host_file: Option<&Path>, call: Option<Call>) -> Result<RunOutcome, String> {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let mut out = RunOutcome::default();
    match host_file {
        Some(path) => {
            let src = std::fs::read_to_string(path)
                .map_err(|e| format!("宿主描述文件 {path:?} 读取失败: {e}"))?;
            let descriptor =
                HostDescriptor::parse(&src).map_err(|e| format!("宿主描述文件 {path:?} {e}"))?;
            host.install_host_descriptor(&descriptor);
            out.lines.push(format!("宿主描述: {}", path.display()));
        }
        None => {
            if let Some(found) = HostDescriptor::discover(dir)? {
                host.install_host_descriptor(&found.1);
                out.lines.push(format!("宿主描述: {}", found.0.display()));
            }
        }
    }
    let mut id = None;
    match host.load_dir(dir) {
        Ok(loaded) => {
            let manifest = host.manifest_of(&loaded).ok_or("装载后读不到清单")?;
            out.lines.push(format!(
                "已加载 {loaded} v{}（权限: {}）",
                manifest.version,
                permissions_of(&manifest)
            ));
            id = Some(loaded);
        }
        Err(e) => out.error = Some(e.to_string()),
    }
    if let (Some(id), Some(call)) = (id, call) {
        match host.call_plugin_fn(&id, &call.function, &call.args) {
            Ok(v) => out.lines.push(format!("{} = {v}", call.function)),
            Err(e) => out.error = Some(format!("调用 {} 失败: {e}", call.function)),
        }
    }
    out.lines.extend(
        host.take_logs()
            .into_iter()
            .map(|log| format!("[{:?}] {}", log.level, log.message)),
    );
    Ok(out)
}

/// 清单申请的权限和出站地址的一行展示；都没有时是「（无）」。
pub fn permissions_of(m: &PluginManifest) -> String {
    let mut parts: Vec<String> = m.permissions.clone();
    parts.extend(m.net_urls.iter().map(|u| format!("出站地址 {u}")));
    if parts.is_empty() {
        "（无）".into()
    } else {
        parts.join("，")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pluginkit::manifest::Distribution;

    fn write_plugin_dir(dir: &Path, script: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join("plugin.kdl"),
            "id \"cli-demo\"\nname \"CLI Demo\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("main.rhai"), script).unwrap();
    }

    // ---- run ----

    #[test]
    fn run_loads_calls_a_function_and_collects_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("plugins/cli-demo");
        write_plugin_dir(
            &dir,
            r#"let count = 1;
fn bump(n) { count += n; log_info("count = " + count); count; }
"#,
        );
        // 没有宿主描述文件、没找到时不提
        let out = run(&dir, None, None).unwrap();
        assert_eq!(out.error, None);
        assert_eq!(out.lines[0], "已加载 cli-demo v0.1.0（权限: （无））");
        let call = |args: Vec<serde_json::Value>| {
            Some(Call {
                function: "bump".into(),
                args,
            })
        };
        let out = run(&dir, None, call(vec![40.into()])).unwrap();
        assert_eq!(out.lines[1], "bump = 41");
        assert!(out.lines[3].contains("count = 41"), "{out:?}");
        // 参数个数不对：rhai 按签名找不到函数
        let out = run(&dir, None, call(vec![1.into(), 2.into()])).unwrap();
        assert!(
            out.error.as_deref().unwrap().contains("调用 bump 失败"),
            "{out:?}"
        );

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
        let out = run(&dir, None, None).unwrap();
        assert!(out.lines[0].starts_with("宿主描述: "), "{out:?}");
        assert!(!out.lines.iter().any(|l| l.contains("未知权限")), "{out:?}");
        // 显式给的描述文件优先
        let out = run(&dir, Some(&tmp.path().join("pluginkit-host.toml")), None).unwrap();
        assert!(out.lines[0].starts_with("宿主描述: "), "{out:?}");
        // 读不了、解析不了的描述文件是错误
        assert!(
            run(&dir, Some(&tmp.path().join("nope.toml")), None)
                .unwrap_err()
                .contains("读取失败")
        );
        std::fs::write(tmp.path().join("broken.toml"), "not = [valid").unwrap();
        assert!(
            run(&dir, Some(&tmp.path().join("broken.toml")), None)
                .unwrap_err()
                .starts_with("宿主描述文件")
        );
    }

    #[test]
    fn run_reports_load_and_call_failures_with_logs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cli-demo");
        write_plugin_dir(
            &dir,
            "fn plugin_init() { log_error(\"boom\"); throw \"init 失败\"; }",
        );
        let out = run(&dir, None, None).unwrap();
        assert!(
            out.error.as_deref().unwrap().contains("init 失败"),
            "{out:?}"
        );
        // 失败时日志仍然拿得到：插件自己打的错误多半就在里面
        assert!(
            out.lines.iter().any(|l| l.contains("[Error] boom")),
            "{out:?}"
        );
        write_plugin_dir(&dir, "fn bump() { 1; }");
        let out = run(
            &dir,
            None,
            Some(Call {
                function: "nope".into(),
                args: Vec::new(),
            }),
        )
        .unwrap();
        assert!(
            out.error.as_deref().unwrap().contains("调用 nope 失败"),
            "{out:?}"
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

    fn install_zip(dir: &Path, name: &str, manifest: &str) -> Result<InstallOutcome, String> {
        let zip = dir.join(name);
        std::fs::write(
            &zip,
            zip_bytes(&[("plugin.toml", manifest), ("main.rhai", SCRIPT)]),
        )
        .unwrap();
        install(&zip, &dir.join("plugins"), InstallRequest::default())
    }

    #[test]
    fn install_places_the_plugin_without_loading_and_lists_what_it_asks_for() {
        let tmp = tempfile::tempdir().unwrap();
        let outcome = install_zip(tmp.path(), "v1.zip", PLUGIN_TOML).unwrap();
        assert_eq!(outcome.manifest.version, "0.1.0");
        assert_eq!(outcome.change, None);
        assert!(tmp.path().join("plugins/cli-demo/main.rhai").exists());
    }

    #[test]
    fn install_reports_what_an_upgrade_adds() {
        let tmp = tempfile::tempdir().unwrap();
        install_zip(tmp.path(), "v1.zip", PLUGIN_TOML).unwrap();
        let outcome = install_zip(tmp.path(), "v2.zip", PLUGIN_TOML_V2).unwrap();
        assert_eq!(outcome.manifest.version, "0.2.0");
        assert_eq!(
            outcome.change,
            Some(PermissionDiff {
                permissions_added: vec!["storage".into()],
                permissions_removed: Vec::new(),
                net_urls_added: vec!["https://api.example.com/*".into()],
            })
        );
        // 同一个包再装一次：没有新增
        let outcome = install_zip(tmp.path(), "v2-again.zip", PLUGIN_TOML_V2).unwrap();
        let change = outcome.change.unwrap();
        assert!(!change.is_expansion(), "{change:?}");
    }

    #[test]
    fn install_rejects_unsigned_packages_when_a_signature_is_required() {
        let tmp = tempfile::tempdir().unwrap();
        install_zip(tmp.path(), "v1.zip", PLUGIN_TOML).unwrap();
        let err = install(
            &tmp.path().join("v1.zip"),
            &tmp.path().join("strict"),
            InstallRequest {
                require_signature: true,
                ..InstallRequest::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("签名"), "{err}");
        assert!(!tmp.path().join("strict/cli-demo").exists());
    }

    #[test]
    fn list_reports_version_distribution_and_signature_state() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("plugins");
        install_zip(tmp.path(), "unsigned.zip", PLUGIN_TOML).unwrap();
        let plugins = list_installed(&root, &[]).unwrap();
        assert_eq!(plugins.len(), 1, "{plugins:?}");
        assert_eq!(plugins[0].dir, root.join("cli-demo"));
        assert_eq!(plugins[0].manifest.version, "0.1.0");
        assert_eq!(plugins[0].manifest.distribution, Distribution::Source);
        assert_eq!(plugins[0].signature, SignatureStatus::Missing);

        // 签过的插件：公钥在不在可信表里决定有效还是不可信
        let seed = sign::parse_key32(&"11".repeat(32)).unwrap();
        let pubkey = sign::sign_dir(&root.join("cli-demo"), &seed).unwrap();
        let untrusted = SignatureStatus::Untrusted {
            signer: pubkey.clone(),
        };
        assert_eq!(list_installed(&root, &[]).unwrap()[0].signature, untrusted);
        assert_eq!(
            list_installed(&root, std::slice::from_ref(&pubkey)).unwrap()[0].signature,
            SignatureStatus::Valid
        );
        let other = sign::to_hex(&sign::parse_key32(&"22".repeat(32)).unwrap());
        assert_eq!(
            list_installed(&root, &[other]).unwrap()[0].signature,
            untrusted
        );

        // 不存在的目录是错误
        let missing = tmp.path().join("missing");
        assert_eq!(
            list_installed(&missing, &[]).unwrap_err(),
            format!("目录不存在: {}", missing.display())
        );
    }
}
