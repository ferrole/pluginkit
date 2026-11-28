//! 在线安装/卸载：zip 包 → 安全校验 → 原子落盘 → 装载。
//!
//! 流程（教训沿用 macOS dylib 换 inode：覆盖已加载资源不可靠，走 rename）：
//! 1. 解压到 plugins_root 下的 staging 目录（防 zip-slip、限大小）；
//! 2. 验签（[`PluginHost::install_zip_signed`] 无条件验；普通
//!    [`PluginHost::install_zip`] 仅在策略 `require_signed` 时验）——
//!    没有有效签名的包在 staging 就被拒，最终目录分毫不动；
//! 3. manifest 解析校验 + 入口脚本编译预检（与正式引擎同限额）；
//! 4. staging rename 为最终目录（同卷原子；旧目录先 rename 到 .old，
//!    rename 失败回滚——不能先删旧版，两步间崩溃会两头空）；
//! 5. `load_dir` 完整装载（plugin_init 失败会报错，但已落盘，下次启动重试）。

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::PluginError;
use crate::host::PluginHost;
use crate::host::signature_error;
use crate::manifest::PluginManifest;
use crate::sign::SignatureStatus;

/// 安装大小限制（防解压炸弹）。
#[derive(Debug, Clone)]
pub struct InstallLimits {
    /// 单文件解压后上限。
    pub max_file_size: u64,
    /// 全部文件解压后总上限。
    pub max_total_size: u64,
    /// 包内条目数上限。
    pub max_entries: usize,
}

impl Default for InstallLimits {
    fn default() -> Self {
        Self {
            max_file_size: 8 * 1024 * 1024,
            max_total_size: 32 * 1024 * 1024,
            max_entries: 2_000,
        }
    }
}

/// 检查 zip 条目名安全：拒绝绝对路径与 `..` 逃逸（zip-slip）。
fn safe_rel_path(name: &str) -> Result<PathBuf, PluginError> {
    let p = Path::new(name);
    if p.is_absolute() {
        return Err(PluginError::Manifest(format!(
            "zip 条目为绝对路径: {name:?}"
        )));
    }
    let mut rel = PathBuf::new();
    for comp in p.components() {
        match comp {
            std::path::Component::Normal(c) => rel.push(c),
            std::path::Component::CurDir => {}
            _ => {
                return Err(PluginError::Manifest(format!(
                    "zip 条目含非法路径组件: {name:?}"
                )));
            }
        }
    }
    if rel.as_os_str().is_empty() {
        return Err(PluginError::Manifest(format!("zip 条目名为空: {name:?}")));
    }
    Ok(rel)
}

impl PluginHost {
    /// 从 zip 安装插件并装载。zip 布局：`plugin.toml` 在包根，
    /// 或所有文件都在同一个顶层目录下（macOS/Windows 打包工具常见形态）。
    ///
    /// 验签跟随策略：`require_signed` 开启时在 staging 目录验签，没有效
    /// 签名直接拒绝（最终目录分毫不动）；关闭时不验。安装包必须带签名
    /// 的宿主走 [`Self::install_zip_signed`]——那条路与策略无关。
    pub fn install_zip(&self, zip_path: &Path, plugins_root: &Path) -> Result<String, PluginError> {
        self.install_zip_inner(zip_path, plugins_root, self.require_signed())
    }

    /// 强制验签安装：无论策略 `require_signed` 开没开，包里都必须有能被
    /// `policy.trusted_signing_keys` 验过的 `plugin.sig`（市场 / 分发包的
    /// 安装入口）。「本地开发目录可免签」的放宽不延伸到安装包。
    ///
    /// 被拒时返回 [`PluginError::Signature`]（外层 `At` 带 zip 路径），
    /// 可用 [`PluginError::signature_status`] 取拒绝原因；不落盘、不留
    /// staging，已装的旧版保持原样。
    pub fn install_zip_signed(
        &self,
        zip_path: &Path,
        plugins_root: &Path,
    ) -> Result<String, PluginError> {
        self.install_zip_inner(zip_path, plugins_root, true)
    }

    fn install_zip_inner(
        &self,
        zip_path: &Path,
        plugins_root: &Path,
        verify_signature: bool,
    ) -> Result<String, PluginError> {
        let limits = InstallLimits::default();
        let file = std::fs::File::open(zip_path)?;
        let mut archive = zip::ZipArchive::new(file)
            .map_err(|e| PluginError::Manifest(format!("zip 读取失败: {e}")))?;
        if archive.len() > limits.max_entries {
            return Err(PluginError::Manifest(format!(
                "zip 条目数超限（{} > {}）",
                archive.len(),
                limits.max_entries
            )));
        }

        // 第一遍：名字安全检查 + 确定 manifest 位置与顶层前缀
        let mut names: Vec<String> = Vec::new();
        for i in 0..archive.len() {
            let m = archive
                .by_index(i)
                .map_err(|e| PluginError::Manifest(format!("zip 读取失败: {e}")))?;
            if m.size() > limits.max_file_size {
                let name = m.name().unwrap_or_default().to_string();
                return Err(PluginError::Manifest(format!(
                    "zip 内文件 {name:?} 超过单文件上限"
                )));
            }
            let name = m
                .name()
                .map_err(|e| PluginError::Manifest(format!("zip 读取失败: {e}")))?
                .to_string();
            names.push(name);
        }
        let (root_prefix, manifest) = match names.iter().find(|n| n.as_str() == "plugin.toml") {
            Some(_) => (
                PathBuf::new(),
                read_manifest_from(&mut archive, "plugin.toml")?,
            ),
            None => {
                // 找唯一顶层目录里的 plugin.toml，并要求所有条目都在该目录下
                let top = names
                    .iter()
                    .filter_map(|n| {
                        let rel = safe_rel_path(n).ok()?;
                        rel.components()
                            .next()
                            .map(|c| c.as_os_str().to_string_lossy().to_string())
                    })
                    .collect::<std::collections::HashSet<_>>();
                if top.len() != 1 {
                    return Err(PluginError::Manifest(
                        "zip 需包含根级 plugin.toml，或所有文件在同一顶层目录".into(),
                    ));
                }
                let top_dir = top.into_iter().next().unwrap();
                let manifest_path = format!("{top_dir}/plugin.toml");
                if !names.iter().any(|n| n == &manifest_path) {
                    return Err(PluginError::Manifest("zip 内找不到 plugin.toml".into()));
                }
                (
                    PathBuf::from(&top_dir),
                    read_manifest_from(&mut archive, &manifest_path)?,
                )
            }
        };
        manifest.validate()?;

        // staging 目录：解压 → 校验 → rename
        std::fs::create_dir_all(plugins_root)?;
        let staging = plugins_root.join(format!(".staging-{}-{pid}", manifest.id, pid = now_pid()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)?;

        let mut total: u64 = 0;
        for i in 0..archive.len() {
            let mut zf = archive
                .by_index(i)
                .map_err(|e| PluginError::Manifest(format!("zip 读取失败: {e}")))?;
            if zf.is_dir() {
                continue;
            }
            let name = zf
                .name()
                .map_err(|e| PluginError::Manifest(format!("zip 读取失败: {e}")))?;
            let rel = safe_rel_path(&name)?;
            let rel = rel
                .strip_prefix(&root_prefix)
                .map_err(|_| PluginError::Manifest("zip 条目在顶层目录之外".into()))?;
            total += zf.size();
            if total > limits.max_total_size {
                let _ = std::fs::remove_dir_all(&staging);
                return Err(PluginError::Manifest("zip 解压总量超限".into()));
            }
            let dest = staging.join(rel);
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = std::fs::File::create(&dest)?;
            std::io::copy(&mut zf, &mut out)?;
        }

        // 验签在 staging 目录上做（解压后的形态 = 将来落盘的形态），
        // 排在编译预检之前：被改动过的包报的应该是「签名无效」，而不是
        // 它被改动后的脚本碰巧编译不过。
        if verify_signature {
            match self.signature_status(&staging) {
                SignatureStatus::Valid => {}
                status => {
                    let _ = std::fs::remove_dir_all(&staging);
                    return Err(signature_error(zip_path.to_path_buf(), status));
                }
            }
        }

        // 入口产物预检：source 走编译预检（与正式引擎同限额）；grain 走
        // 字节码验证器 + 函数表 sidecar 解析（Program::read 内含 verify）。
        let precheck = match manifest.distribution {
            crate::manifest::Distribution::Source => {
                let script_path = staging.join(&manifest.entry);
                std::fs::read_to_string(&script_path)
                    .map_err(|e| PluginError::Manifest(format!("读入口脚本失败: {e}")))
                    .and_then(|script| {
                        crate::plugin::build_probe_engine(&self.policy)
                            .compile(&script)
                            .map_err(|e| PluginError::Compile(e.to_string()))
                    })
                    .map(|_| ())
            }
            crate::manifest::Distribution::Grain => {
                let artifact_path = staging.join(format!("{}.rgrn", manifest.entry));
                std::fs::read(&artifact_path)
                    .map_err(|e| PluginError::Manifest(format!("读入口产物失败: {e}")))
                    .and_then(|bytes| {
                        rhai::grain::Program::read(&bytes)
                            .map(|_| ())
                            .map_err(|e| PluginError::Compile(format!("grain 产物加载失败: {e}")))
                    })
                    .and_then(|_| crate::sign::read_fn_table(&staging, &manifest.entry).map(|_| ()))
            }
        };
        if let Err(e) = precheck {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
        }

        // 原子落盘：换 inode（同卷 rename）。不能先删旧目录再 rename——
        // 两步之间崩溃/断电旧版就没了。正确姿势：旧 → .old，staging →
        // final，最后删 .old；staging rename 失败则把 .old 改回去回滚。
        let final_dir = plugins_root.join(&manifest.id);
        let old_dir = plugins_root.join(format!(".old-{}-{pid}", manifest.id, pid = now_pid()));
        let _ = std::fs::remove_dir_all(&old_dir);
        if final_dir.exists() {
            std::fs::rename(&final_dir, &old_dir)?;
        }
        if let Err(e) = std::fs::rename(&staging, &final_dir) {
            let _ = std::fs::rename(&old_dir, &final_dir); // 回滚旧版
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e.into());
        }
        let _ = std::fs::remove_dir_all(&old_dir);

        match self.load_dir(&final_dir) {
            Ok(id) => {
                tracing::info!(plugin = %id, from = %zip_path.display(), "zip 安装完成");
                Ok(id)
            }
            Err(e) => {
                // 已落盘但装载失败：保留目录（下次启动重试），错误上报
                Err(PluginError::At {
                    path: final_dir,
                    msg: Box::new(e),
                })
            }
        }
    }

    /// 卸载并删除插件目录（按已加载插件记录的目录；不在 plugins_root
    /// 下的目录只卸载不删，避免误删外部文件）。
    pub fn uninstall(&self, plugin_id: &str, plugins_root: &Path) -> Result<(), PluginError> {
        let dir = self.slot(plugin_id).and_then(|s| s.dir.clone());
        self.unload(plugin_id)?;
        if let Some(dir) = dir
            && dir.starts_with(plugins_root)
        {
            std::fs::remove_dir_all(dir)?;
        }
        Ok(())
    }
}

fn read_manifest_from(
    archive: &mut zip::ZipArchive<std::fs::File>,
    path: &str,
) -> Result<PluginManifest, PluginError> {
    let mut zf = archive
        .by_name(path)
        .map_err(|e| PluginError::Manifest(format!("读 {path} 失败: {e}")))?;
    let mut src = String::new();
    zf.read_to_string(&mut src)
        .map_err(|e| PluginError::Manifest(format!("读 {path} 失败: {e}")))?;
    PluginManifest::parse(&src)
}

fn now_pid() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}
