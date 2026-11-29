//! 安装限额可配；覆盖安装的新版本装载失败时回滚到旧版本。

use std::io::Write;

use pluginkit::{
    BreakerConfig, InstallLimits, InstallOptions, PluginError, PluginHost, SandboxPolicy,
};

fn build_zip(entries: &[(&str, &str)], stored: bool) -> Vec<u8> {
    let cursor = std::io::Cursor::new(Vec::new());
    let mut w = zip::ZipWriter::new(cursor);
    let mut opts = zip::write::SimpleFileOptions::default();
    if stored {
        opts = opts.compression_method(zip::CompressionMethod::Stored);
    }
    for (name, content) in entries {
        w.start_file(*name, opts).unwrap();
        w.write_all(content.as_bytes()).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn write_zip(dir: &std::path::Path, name: &str, entries: &[(&str, &str)]) -> std::path::PathBuf {
    let p = dir.join(name);
    std::fs::write(&p, build_zip(entries, false)).unwrap();
    p
}

fn manifest(version: &str) -> String {
    format!(
        "id = \"up\"\nname = \"up\"\nversion = \"{version}\"\napi_version = 1\npermissions = [\"commands\", \"storage\"]\n"
    )
}

const V1: &str = r#"
fn plugin_init() { register_command("ver", "ver"); storage_set("k", "v1"); }
fn ver() { "v1"; }
"#;

// 新版本迁移成功、改了存储，随后初始化失败
const V2_BROKEN: &str = r#"
fn plugin_migrate(from) { storage_set("k", "migrated"); }
fn plugin_init() { register_command("ver", "ver"); throw "init boom"; }
fn ver() { "v2"; }
"#;

fn entries(version: &str, script: &str) -> Vec<(&'static str, String)> {
    vec![
        ("plugin.toml", manifest(version)),
        ("main.rhai", script.to_string()),
    ]
}

fn write_plugin_zip(
    dir: &std::path::Path,
    zip_name: &str,
    version: &str,
    script: &str,
) -> std::path::PathBuf {
    let owned = entries(version, script);
    let pairs: Vec<(&str, &str)> = owned.iter().map(|(n, c)| (*n, c.as_str())).collect();
    write_zip(dir, zip_name, &pairs)
}

fn host() -> PluginHost {
    PluginHost::new(SandboxPolicy::default(), BreakerConfig::default())
}

fn entries_of(root: &std::path::Path) -> Vec<String> {
    // 限额在解压前就被拒时，插件根目录还没建
    if !root.exists() {
        return Vec::new();
    }
    let mut names: Vec<_> = root
        .read_dir()
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
        .collect();
    names.sort();
    names
}

#[test]
fn install_limits_are_configable_and_leave_no_staging() {
    let h = host();
    assert_eq!(h.install_limits().max_entries, InstallLimits::default().max_entries);
    h.set_install_limits(InstallLimits {
        max_file_size: 20,
        ..InstallLimits::default()
    });
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plugins");
    let zip = write_plugin_zip(tmp.path(), "a.zip", "0.1.0", V1);
    let err = h.install_zip(&zip, &root).unwrap_err();
    assert!(err.to_string().contains("单文件上限"), "{err}");
    assert!(entries_of(&root).is_empty());

    h.set_install_limits(InstallLimits {
        max_file_size: 200,
        max_total_size: 150,
        ..InstallLimits::default()
    });
    let zip = write_plugin_zip(tmp.path(), "b.zip", "0.1.0", V1);
    let err = h.install_zip(&zip, &root).unwrap_err();
    assert!(err.to_string().contains("总量超限"), "{err}");
    assert!(entries_of(&root).is_empty());

    // 放宽到装得下：正常安装，staging 不留
    h.set_install_limits(InstallLimits {
        max_file_size: 4_096,
        max_total_size: 8_192,
        ..InstallLimits::default()
    });
    let zip = write_plugin_zip(tmp.path(), "c.zip", "0.1.0", V1);
    h.install_zip(&zip, &root).unwrap();
    assert_eq!(entries_of(&root), ["up"]);
}

/// 把 `name` 这个条目在 zip 头部声明的大小（压缩、原始）改成 1 字节，
/// 实际内容不动。按文件名定位它的本地文件头和中央目录项。
fn shrink_declared_size(bytes: &mut [u8], name: &str) {
    /// 从 `at` 起逐个走过同一种条目头，找到 `name` 并把它声明的两个大小
    /// 改成 1。本地文件头后面跟着文件数据，要按（改动前的）压缩大小跳过；
    /// 中央目录项不带数据。`layout` 是（两个大小字段的偏移，名字长度的
    /// 偏移，名字的起点，是否跟有数据）。
    fn walk(
        bytes: &mut [u8],
        at: usize,
        layout: ([usize; 2], usize, usize, bool),
        name: &str,
    ) {
        let ([size_a, size_b], len_at, head, has_data) = layout;
        let u16_at = |bytes: &[u8], at: usize| {
            u16::from_le_bytes([bytes[at], bytes[at + 1]]) as usize
        };
        let mut at = at;
        loop {
            // 本地文件头走到中央目录就到底了；中央目录项走到别的签名就到底了
            let at_central = bytes[at..at + 4] == *b"PK\x01\x02";
            if at_central != !has_data {
                panic!("zip 里没有条目 {name}");
            }
            let len = u16_at(bytes, at + len_at);
            let extra = u16_at(bytes, at + len_at + 2);
            let data = u32::from_le_bytes(bytes[at + size_a..at + size_a + 4].try_into().unwrap());
            if &bytes[at + head..at + head + len] == name.as_bytes() {
                for offset in [size_a, size_b] {
                    bytes[at + offset..at + offset + 4].copy_from_slice(&1u32.to_le_bytes());
                }
                return;
            }
            at += head + len + extra + if has_data { data as usize } else { 0 };
        }
    }
    walk(bytes, 0, ([18, 22], 26, 30, true), name);
    let central = bytes.windows(4).position(|w| w == b"PK\x01\x02").unwrap();
    walk(bytes, central, ([20, 24], 28, 46, false), name);
}

/// 实测 zip 库按头部声明的大小读并校验 CRC：大小写小的包在读的时候就被
/// 拒了，轮不到写盘时的字节计量。这条测试钉住的是「这样的包装不上，而且
/// 不留任何东西」，不管由哪一层拦下。
#[test]
fn entry_with_wrong_declared_size_is_rejected_and_leaves_nothing() {
    let h = host();
    h.set_install_limits(InstallLimits {
        max_file_size: 1_000,
        ..InstallLimits::default()
    });
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plugins");
    let mut bytes = build_zip(
        &[
            ("plugin.toml", &manifest("0.1.0")),
            ("main.rhai", V1),
            ("assets.bin", &"x".repeat(5_000)),
        ],
        false,
    );
    shrink_declared_size(&mut bytes, "assets.bin");
    let zip = tmp.path().join("lying.zip");
    std::fs::write(&zip, &bytes).unwrap();

    // 头部说它只有 1 字节，第一遍的声明大小检查放过了它
    h.install_zip(&zip, &root).unwrap_err();
    assert!(h.plugin_ids().is_empty());
    assert!(entries_of(&root).is_empty());
}

#[test]
fn failed_upgrade_rolls_back_dir_plugin_and_storage() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plugins");

    let zip = write_plugin_zip(tmp.path(), "v1.zip", "0.1.0", V1);
    h.install_zip(&zip, &root).unwrap();
    assert_eq!(h.call_command("ver", &[]).unwrap(), "v1");

    let zip = write_plugin_zip(tmp.path(), "v2.zip", "0.2.0", V2_BROKEN);
    let err = h.install_zip(&zip, &root).unwrap_err();
    assert!(
        matches!(err, PluginError::UpdateFailed { restored: None, .. }),
        "实际: {err:?}"
    );
    assert_eq!(err.code(), "update_failed");
    assert!(err.to_string().contains("已回滚到旧版本"), "{err}");
    assert!(err.to_string().contains("init boom"), "{err}");

    // 运行中的是旧版本
    assert_eq!(h.call_command("ver", &[]).unwrap(), "v1");
    assert_eq!(h.manifest_of("up").unwrap().version, "0.1.0");
    assert_eq!(
        h.plugin_state("up"),
        Some(pluginkit::PluginState::Active)
    );
    // 插件存储回到安装前：新版本的 plugin_migrate 写进去的（含 sys.version）都撤掉
    assert_eq!(
        h.plugin_storage("up"),
        [("k".to_string(), serde_json::json!("v1"))]
    );
    // 磁盘上是旧版本，没有 .old / .staging 残留
    let script = std::fs::read_to_string(root.join("up").join("main.rhai")).unwrap();
    assert!(script.contains("\"v1\"") && !script.contains("init boom"));
    assert_eq!(entries_of(&root), ["up"]);
}

#[test]
fn failed_first_install_keeps_the_directory() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plugins");
    let zip = write_plugin_zip(tmp.path(), "v2.zip", "0.2.0", V2_BROKEN);
    let err = h.install_zip(&zip, &root).unwrap_err();
    assert!(matches!(err, PluginError::At { .. }), "实际: {err:?}");
    assert!(err.to_string().contains("init boom"), "{err}");
    assert!(root.join("up").join("main.rhai").exists());
    assert!(h.plugin_ids().is_empty());
}

#[test]
fn successful_upgrade_leaves_no_old_directory() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plugins");
    let zip = write_plugin_zip(tmp.path(), "v1.zip", "0.1.0", V1);
    h.install_zip(&zip, &root).unwrap();
    let zip = write_plugin_zip(tmp.path(), "v2.zip", "0.2.0", V1.replace("\"v1\"", "\"v2\"").as_str());
    h.install_zip(&zip, &root).unwrap();
    assert_eq!(h.call_command("ver", &[]).unwrap(), "v2");
    assert_eq!(entries_of(&root), ["up"]);
}

#[test]
fn install_without_loading_places_files_and_leaves_the_running_plugin_alone() {
    let h = host();
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("plugins");
    let zip = write_plugin_zip(tmp.path(), "v1.zip", "0.1.0", V1);
    h.install_zip(&zip, &root).unwrap();

    // 新版本的 plugin_init 会抛错；不装载就碰不到它
    let zip = write_plugin_zip(tmp.path(), "v2.zip", "0.2.0", V2_BROKEN);
    let id = h
        .install_zip_with(
            &zip,
            &root,
            InstallOptions {
                load: false,
                ..InstallOptions::default()
            },
        )
        .unwrap();
    assert_eq!(id, "up");
    // 运行中的还是旧版本，磁盘上已经是新版本，旧目录删掉了
    assert_eq!(h.call_command("ver", &[]).unwrap(), "v1");
    assert_eq!(h.manifest_of("up").unwrap().version, "0.1.0");
    let script = std::fs::read_to_string(root.join("up").join("main.rhai")).unwrap();
    assert!(script.contains("init boom"));
    assert_eq!(entries_of(&root), ["up"]);
}
