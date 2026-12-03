//! grain 分发包打包：源码插件目录 → 带签名的 grain 分发 zip。
//!
//! 产物布局（不含源码）：清单（`plugin.toml` 或 `plugin.kdl`，沿用源目录的
//! 写法；注入 `distribution = "grain"`）、
//! `<entry>.rgrn` 字节码、`<entry>.fns.json` 函数表、`plugin.sig` 签名。
//! zip 布局与 [`crate::install`] 的 `install_zip` 对齐（manifest 在包根）。
//!
//! 完整性链：签发密钥（seed，作者保密）→ `plugin.sig`；宿主配置
//! `trusted_signing_keys`（公钥）后，`install_zip_signed`（强制验签安装）
//! 或 `require_signed` 下的 `install_zip` / `load_dir` 都会拒绝篡改过的
//! 产物。
//!
//! 工具入口：`pluginkit-build pack <dir> --out <zip> --key-file <seed 文件>`
//! （或 `--key <seed>`）。

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use crate::error::PluginError;
use crate::manifest::{Distribution, PluginManifest};
use crate::sign;

/// 打包结果（工具展示用）。
#[derive(Debug, Clone)]
pub struct PackResult {
    /// 生成的 zip 路径。
    pub zip_path: PathBuf,
    /// (包内文件名, 字节数) 列表。
    pub files: Vec<(String, u64)>,
    /// 签名公钥 hex（未签名打包时为 None）。
    pub pubkey_hex: Option<String>,
}

/// 把源码插件目录打包成 grain 分发 zip。
///
/// - `seed_hex`：ed25519 签发密钥（64 hex 字符）。None = 不签名（配合
///   宿主 `require_signed = false` 的渠道）。
/// - 源码（`<entry>` 本体）不进包；entry 保持逻辑名，宿主按
///   `<entry>.rgrn` 约定派生查找。
pub fn pack_grain_zip(
    src_dir: &Path,
    out_zip: &Path,
    seed_hex: Option<&str>,
) -> Result<PackResult, PluginError> {
    pack_grain_zip_with_sections(src_dir, out_zip, seed_hex, &[])
}

/// [`pack_grain_zip`]：`sections` 是宿主认领的清单段名，KDL 清单里的这些
/// 顶层节点原样进包。
pub fn pack_grain_zip_with_sections(
    src_dir: &Path,
    out_zip: &Path,
    seed_hex: Option<&str>,
    sections: &[String],
) -> Result<PackResult, PluginError> {
    let (manifest_path, mut manifest) =
        crate::manifest::read_dir_manifest_with_sections(src_dir, sections)?;
    let manifest_name = manifest_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if manifest.distribution == Distribution::Grain {
        return Err(PluginError::Manifest(
            "源目录已是 grain 分发形态（distribution = \"grain\"），pack 需要源码目录".into(),
        ));
    }

    // 编译：与宿主正式引擎同限额；零 residual 才能出包
    let script =
        std::fs::read_to_string(src_dir.join(&manifest.entry)).map_err(|e| PluginError::At {
            path: src_dir.join(&manifest.entry),
            msg: Box::new(e.into()),
        })?;
    let engine = crate::plugin::build_probe_engine(&crate::SandboxPolicy::default());
    let ast = engine
        .compile(&script)
        .map_err(|e| PluginError::Compile(e.to_string()))?;
    let program = rhai::grain::Compiler::new().compile(&ast);
    if program.residual_count() > 0 {
        let unsupported = program
            .first_unsupported()
            .map_or_else(String::new, |(what, pos)| format!("（{what} {pos}）"));
        return Err(PluginError::Compile(format!(
            "{} 个 AST 节点无法降级为字节码{unsupported}",
            program.residual_count()
        )));
    }
    let artifact = program
        .write()
        .map_err(|e| PluginError::Compile(format!("写出字节码失败: {e}")))?;
    let fn_table: Vec<sign::FnEntry> = ast
        .iter_functions()
        .map(|f| sign::FnEntry {
            name: f.name.to_string(),
            argc: f.params.len(),
        })
        .collect();

    // staging：组出标准插件目录（manifest 注入 distribution），在其上
    // 签名——payload 与宿主解压后验签的目录形态逐字节一致。
    let staging = staging_dir(&manifest.id)?;
    let staged = stage_plugin(
        &staging,
        &mut manifest,
        manifest_name,
        &artifact,
        &fn_table,
        seed_hex,
        sections,
    );
    let packed = staged.and_then(|pubkey| {
        let files = write_zip(&staging, out_zip, &manifest, manifest_name)?;
        self_check(
            out_zip,
            &staging,
            &manifest,
            manifest_name,
            sections,
            seed_hex.is_some(),
            pubkey.as_deref().unwrap_or(""),
        )?;
        Ok(PackResult {
            zip_path: out_zip.to_path_buf(),
            files,
            pubkey_hex: pubkey,
        })
    });
    let _ = std::fs::remove_dir_all(&staging);
    packed
}

/// staging 目录：避免引入 tempfile 生产依赖，手动建临时目录。
/// pid + 毫秒 + 进程内原子序号：并行 pack 不能撞目录（同毫秒并发是实测
/// 踩过的坑——互删 staging 会以 EINVAL 随机炸掉其中一方）。
fn staging_dir(id: &str) -> Result<PathBuf, PluginError> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let dir = std::env::temp_dir().join(format!(
        "pluginkit-pack-{}-{}-{}-{}",
        id,
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0),
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// 组装 staging 插件目录；签名时返回公钥 hex。
#[allow(clippy::type_complexity)]
fn stage_plugin(
    staging: &Path,
    manifest: &mut PluginManifest,
    manifest_name: &str,
    artifact: &[u8],
    fn_table: &[sign::FnEntry],
    seed_hex: Option<&str>,
    sections: &[String],
) -> Result<Option<String>, PluginError> {
    manifest.distribution = Distribution::Grain;
    // 清单沿用源目录的写法：KDL 进、KDL 出
    let dist_manifest = match crate::ManifestFormat::of(manifest_name) {
        Some(crate::ManifestFormat::Kdl) => crate::manifest_kdl::write(manifest),
        _ => toml::to_string_pretty(&*manifest)
            .map_err(|e| PluginError::Manifest(format!("manifest 序列化失败: {e}")))?,
    };
    std::fs::write(staging.join(manifest_name), dist_manifest)?;
    let artifact_name = format!("{}.rgrn", manifest.entry);
    std::fs::write(staging.join(&artifact_name), artifact)?;
    std::fs::write(
        staging.join(format!("{}.fns.json", manifest.entry)),
        serde_json::to_vec_pretty(fn_table).unwrap(),
    )?;

    // 签名文件格式（签名 + 签发公钥）只在 sign_dir 定义，与 sign 子命令同源。
    let pubkey_hex = seed_hex.map(|seed| -> Result<String, PluginError> {
        let seed = sign::parse_key32(seed.trim()).map_err(PluginError::Manifest)?;
        sign::sign_dir_with_sections(staging, &seed, sections)
    });
    pubkey_hex.transpose()
}

/// 打 zip：manifest 在包根（`install_zip` 两遍扫描的根形态）。
fn write_zip(
    staging: &Path,
    out_zip: &Path,
    manifest: &PluginManifest,
    manifest_name: &str,
) -> Result<Vec<(String, u64)>, PluginError> {
    if let Some(parent) = out_zip.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let mut names = vec![
        manifest_name.to_string(),
        format!("{}.rgrn", manifest.entry),
        format!("{}.fns.json", manifest.entry),
    ];
    if staging.join(sign::SIG_FILE).exists() {
        names.push(sign::SIG_FILE.to_string());
    }
    let file = std::fs::File::create(out_zip)?;
    let mut zw = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    let mut files = Vec::new();
    for name in &names {
        let bytes = std::fs::read(staging.join(name))?;
        zw.start_file(name.as_str(), options)
            .map_err(std::convert::Into::<std::io::Error>::into)?;
        zw.write_all(&bytes)?;
        files.push((name.clone(), bytes.len() as u64));
    }
    zw.finish()
        .map_err(std::convert::Into::<std::io::Error>::into)?;
    Ok(files)
}

/// 出包前自检：zip 解回来能过验证器/manifest 解析，包内签名验得过。
fn self_check(
    out_zip: &Path,
    staging: &Path,
    manifest: &PluginManifest,
    manifest_name: &str,
    sections: &[String],
    signed: bool,
    pubkey_hex: &str,
) -> Result<(), PluginError> {
    let file = std::fs::File::open(out_zip)?;
    let mut archive =
        zip::ZipArchive::new(file).map_err(std::convert::Into::<std::io::Error>::into)?;
    for name in [
        format!("{}.rgrn", manifest.entry),
        manifest_name.to_string(),
    ] {
        let mut zf = archive
            .by_name(&name)
            .map_err(std::convert::Into::<std::io::Error>::into)?;
        let mut bytes = Vec::new();
        zf.read_to_end(&mut bytes)?;
        if name.ends_with(".rgrn") {
            rhai::grain::Program::read(&bytes)
                .map_err(|e| PluginError::Compile(format!("打包自检失败（{name}）: {e}")))?;
        } else {
            PluginManifest::parse_named_with_sections(
                manifest_name,
                &String::from_utf8_lossy(&bytes),
                sections,
            )?;
        }
    }
    if signed {
        let mut zf = archive
            .by_name(sign::SIG_FILE)
            .map_err(std::convert::Into::<std::io::Error>::into)?;
        let mut sig_bytes = Vec::new();
        zf.read_to_end(&mut sig_bytes)?;
        let sig_hex = String::from_utf8_lossy(&sig_bytes);
        std::fs::write(staging.join(sign::SIG_FILE), sig_hex.trim())?;
        debug_assert_eq!(
            sign::verify_dir_with_sections(staging, &[pubkey_hex.to_string()], sections),
            sign::SignatureStatus::Valid,
            "打包自检：包内签名必须验过"
        );
    }
    Ok(())
}
