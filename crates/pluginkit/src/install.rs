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
//! 5. `load_dir` 完整装载。首次安装时装载失败：已落盘，下次启动重试。
//!    覆盖安装时装载失败：回滚到旧版本（目录、运行中的插件、插件存储）。

use std::io::Read;
use std::path::{Path, PathBuf};

use crate::error::PluginError;
use crate::host::PluginHost;
use crate::host::signature_error;
use crate::manifest::PluginManifest;
use crate::plugin::{lock_read, lock_write};
use crate::sign::SignatureStatus;

/// [`PluginHost::install_zip_with`] 的选项。
#[derive(Debug, Clone, Copy)]
pub struct InstallOptions {
    /// 无条件验签，不看策略 `require_signed`。
    pub require_signature: bool,
    /// 落盘后装载。关掉的话只校验、落盘：给装载时机由自己安排的宿主用
    /// （先让用户确认新版本的权限、启动时统一装载），命令行安装也走这里。
    /// 没有装载这一步，也就没有需要回滚的失败，旧版本的目录在落盘后删除。
    pub load: bool,
}

impl Default for InstallOptions {
    /// 验签跟随策略，落盘后装载。
    fn default() -> Self {
        Self {
            require_signature: false,
            load: true,
        }
    }
}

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
    /// 安装包的解压限额（防解压炸弹）。按单文件、总量、条目数三个维度
    /// 限制，缺省是 [`InstallLimits::default`]。
    pub fn install_limits(&self) -> InstallLimits {
        lock_read(&self.install_limits).clone()
    }

    /// 换安装包的解压限额，对之后的安装生效。
    pub fn set_install_limits(&self, limits: InstallLimits) {
        *lock_write(&self.install_limits) = limits;
    }

    /// 从 zip 安装插件并装载。zip 布局：清单（`plugin.toml` 或
    /// `plugin.kdl`，只能有一个）在包根，或所有文件都在同一个顶层目录下
    /// （macOS/Windows 打包工具常见形态）。
    ///
    /// 验签跟随策略：`require_signed` 开启时在 staging 目录验签，没有效
    /// 签名直接拒绝（最终目录分毫不动）；关闭时不验。安装包必须带签名
    /// 的宿主走 [`Self::install_zip_signed`]——那条路与策略无关。
    pub fn install_zip(&self, zip_path: &Path, plugins_root: &Path) -> Result<String, PluginError> {
        self.install_zip_with(zip_path, plugins_root, InstallOptions::default())
    }

    /// 按给定选项安装：[`Self::install_zip`]、[`Self::install_zip_signed`]
    /// 和「只落盘不装载」都是它的特例。
    pub fn install_zip_with(
        &self,
        zip_path: &Path,
        plugins_root: &Path,
        options: InstallOptions,
    ) -> Result<String, PluginError> {
        let verify_signature = options.require_signature || self.require_signed();
        self.install_zip_inner(zip_path, plugins_root, verify_signature, options.load)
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
        self.install_zip_with(
            zip_path,
            plugins_root,
            InstallOptions {
                require_signature: true,
                ..InstallOptions::default()
            },
        )
    }

    fn install_zip_inner(
        &self,
        zip_path: &Path,
        plugins_root: &Path,
        verify_signature: bool,
        load: bool,
    ) -> Result<String, PluginError> {
        let limits = self.install_limits();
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
        let (root_prefix, manifest_path, manifest_src) = match zip_manifest_name(&names, "")? {
            Some(path) => (
                PathBuf::new(),
                path.clone(),
                read_manifest_from(&mut archive, &path)?,
            ),
            None => {
                // 找唯一顶层目录里的清单（plugin.toml / plugin.kdl），并要求
                // 所有条目都在该目录下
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
                        "zip 需包含根级清单（plugin.toml 或 plugin.kdl），或所有文件在同一顶层目录"
                            .into(),
                    ));
                }
                let top_dir = top.into_iter().next().unwrap();
                match zip_manifest_name(&names, &format!("{top_dir}/"))? {
                    Some(path) => (
                        PathBuf::from(&top_dir),
                        path.clone(),
                        read_manifest_from(&mut archive, &path)?,
                    ),
                    None => {
                        return Err(PluginError::Manifest(
                            "zip 内找不到清单（plugin.toml 或 plugin.kdl）".into(),
                        ));
                    }
                }
            }
        };
        let manifest = PluginManifest::parse_named_with_sections(
            Path::new(&manifest_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default(),
            &manifest_src,
            &self.manifest_sections(),
        )?;
        manifest.validate()?;
        self.check_plugin_host(&manifest)?;

        // staging 目录：解压 → 校验 → rename
        std::fs::create_dir_all(plugins_root)?;
        let staging = plugins_root.join(format!(".staging-{}-{pid}", manifest.id, pid = now_pid()));
        let _ = std::fs::remove_dir_all(&staging);
        std::fs::create_dir_all(&staging)?;

        let mut total: u64 = 0;
        let extracted = (|| -> Result<(), PluginError> {
            for i in 0..archive.len() {
                let mut zf = archive
                    .by_index(i)
                    .map_err(|e| PluginError::Manifest(format!("zip 读取失败: {e}")))?;
                if zf.is_dir() {
                    continue;
                }
                let name = zf
                    .name()
                    .map_err(|e| PluginError::Manifest(format!("zip 读取失败: {e}")))?
                    .to_string();
                let rel = safe_rel_path(&name)?;
                let rel = rel
                    .strip_prefix(&root_prefix)
                    .map_err(|_| PluginError::Manifest("zip 条目在顶层目录之外".into()))?;
                // 按实际写盘的字节数卡单文件和总量两个上限，多读一个字节就
                // 判定超限。zip 库本身按头部声明的大小读并校验 CRC，这里
                // 不依赖它：无上限的 io::copy 接的是外部输入。
                let room = limits
                    .max_file_size
                    .min(limits.max_total_size.saturating_sub(total))
                    .saturating_add(1);
                let dest = staging.join(rel);
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let mut out = std::fs::File::create(&dest)?;
                let written = std::io::copy(&mut (&mut zf).take(room), &mut out)?;
                if written == room {
                    return Err(PluginError::Manifest(if written > limits.max_file_size {
                        format!("zip 内文件 {name:?} 解压后超过单文件上限")
                    } else {
                        "zip 解压总量超限".into()
                    }));
                }
                total += written;
            }
            Ok(())
        })();
        if let Err(e) = extracted {
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e);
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
        // 覆盖安装：旧版本留到新版本装载成功之后才删。装载失败会把磁盘上的
        // 目录、运行中的插件和插件存储都恢复成安装前的样子——新版本的
        // plugin_migrate 可能已经改过存储，所以装载前先给它留一份快照。
        let upgrading = final_dir.exists();
        let storage_before = upgrading.then(|| self.plugin_storage(&manifest.id));
        if upgrading {
            std::fs::rename(&final_dir, &old_dir)?;
        }
        if let Err(e) = std::fs::rename(&staging, &final_dir) {
            let _ = std::fs::rename(&old_dir, &final_dir); // 回滚旧版
            let _ = std::fs::remove_dir_all(&staging);
            return Err(e.into());
        }

        if !load {
            let _ = std::fs::remove_dir_all(&old_dir);
            return Ok(manifest.id);
        }

        let loaded = self.load_dir(&final_dir);
        match loaded {
            Ok(id) => {
                let _ = std::fs::remove_dir_all(&old_dir);
                tracing::info!(plugin = %id, from = %zip_path.display(), "zip 安装完成");
                Ok(id)
            }
            // 首次安装：已落盘但装载失败，保留目录（下次启动重试），错误上报
            Err(e) if !upgrading => Err(PluginError::At {
                path: final_dir,
                msg: Box::new(e),
            }),
            Err(e) => {
                let restored = self
                    .rollback_install(&final_dir, &old_dir, &manifest.id, storage_before)
                    .err();
                match &restored {
                    None => tracing::warn!(
                        plugin = %manifest.id,
                        from = %zip_path.display(),
                        error = %e,
                        "新版本装载失败，已回滚到旧版本"
                    ),
                    Some(r) => tracing::error!(
                        plugin = %manifest.id,
                        from = %zip_path.display(),
                        error = %e,
                        restore_error = %r,
                        "新版本装载失败，回滚旧版本也失败了"
                    ),
                }
                Err(PluginError::UpdateFailed {
                    error: Box::new(e),
                    restored: restored.map(Box::new),
                })
            }
        }
    }

    /// 覆盖安装失败后的回滚：拿掉新版本的目录，把旧目录改回来，插件存储
    /// 换回安装前的内容，再把旧版本装回来。
    fn rollback_install(
        &self,
        final_dir: &Path,
        old_dir: &Path,
        plugin_id: &str,
        storage_before: Option<Vec<(String, serde_json::Value)>>,
    ) -> Result<(), PluginError> {
        // 失败的装载多半已经把旧插件卸了；早期失败（如 api_version 不符）
        // 时旧插件还在，重装一遍等于原地重载，所以这里一律先卸
        let _ = self.unload(plugin_id);
        std::fs::remove_dir_all(final_dir)?;
        std::fs::rename(old_dir, final_dir)?;
        self.replace_plugin_storage(plugin_id, storage_before.unwrap_or_default());
        self.load_dir(final_dir).map(|_| ())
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

/// zip 里指定前缀下的清单条目（`<前缀>plugin.toml` 或 `<前缀>plugin.kdl`）。
/// 都没有返回 `None`，两个都在报错。
fn zip_manifest_name(names: &[String], prefix: &str) -> Result<Option<String>, PluginError> {
    let found: Vec<String> = crate::MANIFEST_FILES
        .iter()
        .map(|file| format!("{prefix}{file}"))
        .filter(|candidate| names.contains(candidate))
        .collect();
    match found.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        _ => Err(PluginError::Manifest(format!(
            "zip 里 {} 和 {} 都有，只能有一个",
            crate::MANIFEST_FILE,
            crate::MANIFEST_KDL_FILE
        ))),
    }
}

/// 从 zip 里读出清单文本（按文件名选写法的解析由调用方做）。
fn read_manifest_from(
    archive: &mut zip::ZipArchive<std::fs::File>,
    path: &str,
) -> Result<String, PluginError> {
    let mut zf = archive
        .by_name(path)
        .map_err(|e| PluginError::Manifest(format!("读 {path} 失败: {e}")))?;
    let mut src = String::new();
    zf.read_to_string(&mut src)
        .map_err(|e| PluginError::Manifest(format!("读 {path} 失败: {e}")))?;
    Ok(src)
}

/// 安装中途崩溃留下的目录最小要多久才清：正在进行的安装（别的进程）的
/// staging 目录总是在最近改动过的。
const LEFTOVER_MIN_AGE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// 清掉安装中途崩溃留下的 `.staging-*`、`.old-*` 目录，返回删掉的路径。
/// 宿主启动时、装载插件之前调一次。只动改动时间早于十分钟前的那种：别的
/// 进程正在往同一个目录装插件时，它正在用的 staging 目录不会被误删。
/// 单个目录删不掉只告警、跳过；读不了 `plugins_root` 才报错。
pub fn sweep_install_leftovers(plugins_root: &Path) -> std::io::Result<Vec<PathBuf>> {
    let cutoff = std::time::SystemTime::now()
        .checked_sub(LEFTOVER_MIN_AGE)
        .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
    let mut removed = Vec::new();
    for entry in std::fs::read_dir(plugins_root)? {
        let path = match entry {
            Ok(entry) => entry.path(),
            Err(e) => {
                tracing::warn!(target: "pluginkit", error = %e, "读取插件目录失败");
                continue;
            }
        };
        let is_leftover = path.is_dir()
            && path.file_name().is_some_and(|name| {
                let name = name.to_string_lossy();
                name.starts_with(".staging-") || name.starts_with(".old-")
            });
        if !is_leftover {
            continue;
        }
        let stale = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .is_ok_and(|modified| modified < cutoff);
        if !stale {
            continue;
        }
        match std::fs::remove_dir_all(&path) {
            Ok(()) => removed.push(path),
            Err(e) => tracing::warn!(
                target: "pluginkit",
                path = %path.display(),
                error = %e,
                "安装残留目录删不掉，跳过"
            ),
        }
    }
    Ok(removed)
}

fn now_pid() -> u128 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}
