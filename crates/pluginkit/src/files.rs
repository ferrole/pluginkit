//! 文件能力域（roadmap §2.4）：每插件一个宿主管的沙箱目录。
//!
//! 消灭「定制 task kind 泛滥」的根：给下载产物落盘一个正式通道，
//! 路径固定为 `<root>/<plugin_id>/<name>`（root 由宿主
//! [`PluginHost::set_files_root`](crate::host::PluginHost::set_files_root)
//! 配置；None = 未配置，文件函数一律不注册——沿用「没人消费宁可
//! 不存在」哲学，与 ui_ready gating 同款）。
//!
//! 三道防线（与 storage 同哲学）：
//! 1. 命名空间隔离：name 白名单校验（禁路径分隔符/`..`/前导点），
//!    插件看不到也写不到沙箱目录以外；
//! 2. 配额（[`SandboxPolicy`] 的 max_file_count / max_file_bytes /
//!    max_files_total_bytes）：超限报脚本错误，消息给行动指引；
//! 3. 出口收口：`file_copy` 导出通道只有宿主注册了导出处理器才存在，
//!    目标合法性（白名单目录等）完全由宿主 handler 负责，core 不猜。
//!
//! 写盘即时落盘（它本来就是磁盘存储，没有「提交」语义）；磁盘满/
//! 权限等 IO 错误转脚本错误。文件在盘上不在宿主内存里，所以
//! `storage_snapshot` 同级不提供文件快照——宿主自查 root。

use std::path::{Path, PathBuf};

use crate::policy::SandboxPolicy;

/// 导出通道处理器（`PluginHost::set_file_export_handler` 注册）：
/// `plugin_id` + 沙箱内 `name` + 脚本给的 `dest` 路径。目标合法性
/// （白名单目录、扩展名约束等）与实际复制动作都由宿主负责——宿主
/// 同时掌握 files root 与导出白名单，core 不替它做决定。
pub type FileExportFn =
    std::sync::Arc<dyn Fn(&str, &str, &Path) -> Result<(), String> + Send + Sync>;

/// 沙箱文件存储：root + 三项配额。每个引擎构建期克隆一份 Arc，
/// 闭包里按 plugin_id 分命名空间操作。
#[derive(Debug, Clone)]
pub struct FileStore {
    root: PathBuf,
    max_file_count: usize,
    max_file_bytes: usize,
    max_files_total_bytes: usize,
}

impl FileStore {
    pub fn new(root: PathBuf, policy: &SandboxPolicy) -> Self {
        Self {
            root,
            max_file_count: policy.max_file_count,
            max_file_bytes: policy.max_file_bytes,
            max_files_total_bytes: policy.max_files_total_bytes,
        }
    }

    /// 文件名白名单：禁 `/`、`\`、`..`、空串、前导 `.`，长度 ≤128 字节。
    /// 违者报脚本错误（消息说明哪条规则）。
    pub fn validate_name(name: &str) -> Result<(), String> {
        if name.is_empty() {
            return Err("文件名不能为空".into());
        }
        if name.len() > 128 {
            return Err(format!("文件名过长（{} 字节 > 上限 128）", name.len()));
        }
        if name.starts_with('.') {
            return Err("文件名不能以 . 开头（隐藏/相对路径语义保留给宿主）".into());
        }
        if name.contains('/') || name.contains('\\') {
            return Err(
                "文件名不允许包含路径分隔符（/ 或 \\）——文件只在插件自己的沙箱目录内".into(),
            );
        }
        if name.contains("..") {
            return Err("文件名不允许包含 ..（防路径穿越）".into());
        }
        if name.contains('\0') {
            return Err("文件名不允许包含 NUL 字节".into());
        }
        Ok(())
    }

    fn plugin_dir(&self, plugin_id: &str) -> PathBuf {
        // plugin_id 是 manifest 校验过的 slug（小写字母/数字/-/_），拼路径安全
        self.root.join(plugin_id)
    }

    /// 写入（整文件覆盖）。替换已有文件不受文件数配额限制（否则删旧
    /// 重建才能更新一行字节，配额就从「防膨胀」变成了「防更新」），
    /// 但单文件/总量限制照常生效。
    pub fn write(&self, plugin_id: &str, name: &str, bytes: &[u8]) -> Result<(), String> {
        Self::validate_name(name)?;
        let dir = self.plugin_dir(plugin_id);
        std::fs::create_dir_all(&dir).map_err(|e| format!("创建插件文件目录失败: {e}"))?;
        let dest = dir.join(name);
        let existed = dest.is_file();
        if !existed {
            let count = file_count(&dir);
            if count >= self.max_file_count {
                return Err(format!(
                    "文件数达到上限 {0}（当前 {1} 个）——先 file_delete 清理旧文件，或让宿主调高 max_file_count",
                    self.max_file_count, count
                ));
            }
        }
        if bytes.len() > self.max_file_bytes {
            return Err(format!(
                "单文件过大（{} 字节 > 上限 {}）——拆分或压缩后再写",
                bytes.len(),
                self.max_file_bytes
            ));
        }
        // 总量按「替换后」的净增量算：替换时旧文件先减掉
        let existing = if existed {
            dest.metadata().map(|m| m.len() as usize).unwrap_or(0)
        } else {
            0
        };
        let total = total_bytes(&dir) + bytes.len().saturating_sub(existing);
        if total > self.max_files_total_bytes {
            return Err(format!(
                "文件总大小超过上限 {}（本次写入后约 {} 字节）——file_delete 清理旧文件，或让宿主调高 max_files_total_bytes",
                self.max_files_total_bytes, total
            ));
        }
        std::fs::write(&dest, bytes).map_err(|e| format!("写文件失败（磁盘满/权限？）: {e}"))
    }

    /// 读取；不存在返回 None（脚本侧得到 ()）。
    pub fn read(&self, plugin_id: &str, name: &str) -> Option<Vec<u8>> {
        Self::validate_name(name).ok()?;
        std::fs::read(self.plugin_dir(plugin_id).join(name)).ok()
    }

    /// 元信息：(存在, 字节数)。不存在时 size 为 0。
    pub fn meta(&self, plugin_id: &str, name: &str) -> (bool, i64) {
        match Self::validate_name(name) {
            Ok(()) => match std::fs::metadata(self.plugin_dir(plugin_id).join(name)) {
                Ok(m) => (true, m.len() as i64),
                Err(_) => (false, 0),
            },
            Err(_) => (false, 0),
        }
    }

    /// 删除；不存在返回 false，其他 IO 错误（权限等）报错误而不是
    /// 静默 false——「删不掉」和「本来就没有」是两件事。
    pub fn delete(&self, plugin_id: &str, name: &str) -> Result<bool, String> {
        Self::validate_name(name)?;
        match std::fs::remove_file(self.plugin_dir(plugin_id).join(name)) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("删除文件失败: {e}")),
        }
    }

    /// 文件名清单（只含普通文件，按键名排序）。
    pub fn list(&self, plugin_id: &str) -> Vec<String> {
        let dir = self.plugin_dir(plugin_id);
        let mut names: Vec<String> = std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .filter_map(|e| e.file_name().into_string().ok())
            .collect();
        names.sort();
        names
    }
}

/// 目录下普通文件数（目录不存在算 0）。
fn file_count(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .count()
}

/// 目录下普通文件字节总量（目录不存在算 0）。
fn total_bytes(dir: &Path) -> usize {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len() as usize)
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store(root: &Path) -> FileStore {
        FileStore::new(
            root.to_path_buf(),
            &SandboxPolicy {
                max_file_count: 2,
                max_file_bytes: 100,
                max_files_total_bytes: 150,
                ..SandboxPolicy::default()
            },
        )
    }

    #[test]
    fn name_validation() {
        for bad in ["", "a/b", "a\\b", "..", "a..b", ".hidden", "x\0y"] {
            assert!(FileStore::validate_name(bad).is_err(), "{bad:?} 应被拒");
        }
        assert!(FileStore::validate_name(&"x".repeat(129)).is_err());
        for good in ["cover.png", "cache_v2.json", "数据-1.bin"] {
            assert!(FileStore::validate_name(good).is_ok(), "{good:?} 应通过");
        }
        assert!(FileStore::validate_name(&"x".repeat(128)).is_ok());
    }

    #[test]
    fn write_read_meta_delete_list_roundtrip() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        s.write("p1", "b.bin", b"hello").unwrap();
        assert_eq!(s.read("p1", "b.bin").as_deref(), Some(b"hello".as_slice()));
        assert_eq!(s.meta("p1", "b.bin"), (true, 5));
        assert_eq!(s.meta("p1", "missing"), (false, 0));
        assert_eq!(s.read("p1", "missing"), None);
        assert_eq!(s.list("p1"), ["b.bin"]);
        // 命名空间隔离：另一插件看不到
        assert_eq!(s.list("p2"), Vec::<String>::new());
        assert!(s.read("p2", "b.bin").is_none());
        assert!(s.delete("p1", "b.bin").unwrap());
        assert!(!s.delete("p1", "b.bin").unwrap());
        // 非法名字在 delete 处同样被拒
        assert!(s.delete("p1", "../escape").is_err());
    }

    #[test]
    fn quotas_count_single_file_total() {
        let tmp = tempfile::tempdir().unwrap();
        let s = store(tmp.path());
        s.write("p", "a", &[b'x'; 60]).unwrap();
        // 文件数上限 2：第三个被拒
        s.write("p", "b", &[b'x'; 60]).unwrap();
        let err = s.write("p", "c", b"x").unwrap_err();
        assert!(err.contains("文件数达到上限"), "{err}");
        // 单文件上限 100
        let err = s.write("p", "b", &[b'x'; 101]).unwrap_err();
        assert!(err.contains("单文件过大"), "{err}");
        // 总量上限 150：替换 b（60B）为 90B 后总量 = 60+90=150 恰好不超；再来一点就超
        s.write("p", "b", &[b'x'; 90]).unwrap();
        let err = s.write("p", "b", &[b'x'; 91]).unwrap_err();
        assert!(err.contains("文件总大小"), "{err}");
        // 替换已有文件不受文件数限制（a/b 都在，仍可覆写更小内容）
        s.write("p", "b", b"small").unwrap();
        assert_eq!(s.read("p", "b").as_deref(), Some(b"small".as_slice()));
    }

    // -----------------------------------------------------------------
    // 宿主级：脚本 API 的注册 gating 与读写链路。
    // -----------------------------------------------------------------

    const MANIFEST: &str = r#"
id = "filed"
name = "Filed"
version = "0.1.0"
api_version = 1
permissions = ["files", "commands", "storage"]
"#;

    /// hello 的 base64（读回断言用）。
    const HELLO_B64: &str = "aGVsbG8=";

    fn host_with_files(export: bool) -> (crate::host::PluginHost, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let h = crate::host::PluginHost::new(
            SandboxPolicy::default(),
            crate::policy::BreakerConfig::default(),
        );
        h.set_files_root(Some(tmp.path().to_path_buf()));
        if export {
            // 导出动作由宿主全权负责：测试里只记录目标路径（目标合法性
            // 校验正是宿主 handler 的职责，core 不做）。
            h.set_file_export_handler(std::sync::Arc::new(|_pid, _name, dest| {
                EXPORTS.lock().unwrap().push(dest.display().to_string());
                Ok(())
            }));
        }
        h.load_source(
            MANIFEST,
            r#"
fn plugin_init() {
    register_command("put", "do_put");
    register_command("get", "do_get");
    register_command("meta", "do_meta");
    register_command("del", "do_del");
    register_command("list", "do_list");
    register_command("copy", "do_copy");
}
fn do_put() { file_write_b64("cover.png", "aGVsbG8="); }
fn do_get() { let v = file_read_b64("cover.png"); if is_nil(v) { "NIL" } else { v } }
fn do_meta() { let m = file_meta("cover.png"); #{ exists: m.exists, size: m.size }; }
fn do_del() { file_delete("cover.png"); }
fn do_list() { file_list(); }
fn do_copy() { file_copy("cover.png", "/tmp/anyemu-test-export/cover.png"); }
"#,
        )
        .unwrap();
        (h, tmp)
    }

    static EXPORTS: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());

    #[test]
    fn script_files_api_roundtrip() {
        let (h, tmp) = host_with_files(true);
        h.call_command("put", &[]).unwrap();
        // 即时落盘：文件就在 root/<plugin_id>/ 下
        let on_disk = tmp.path().join("filed").join("cover.png");
        assert_eq!(
            std::fs::read(&on_disk).ok().as_deref(),
            Some(b"hello".as_slice())
        );
        assert_eq!(
            h.call_command("get", &[]).unwrap(),
            serde_json::json!(HELLO_B64)
        );
        assert_eq!(
            h.call_command("meta", &[]).unwrap(),
            serde_json::json!({ "exists": true, "size": 5 })
        );
        assert_eq!(
            h.call_command("list", &[]).unwrap(),
            serde_json::json!(["cover.png"])
        );
        // 导出通道：handler 收到 (plugin_id, name, dest)（合法性宿主管）
        h.call_command("copy", &[]).unwrap();
        assert_eq!(
            EXPORTS.lock().unwrap().as_slice(),
            ["/tmp/anyemu-test-export/cover.png"]
        );
        assert_eq!(h.call_command("del", &[]).unwrap(), serde_json::json!(true));
        assert_eq!(
            h.call_command("get", &[]).unwrap(),
            serde_json::json!("NIL") // 不存在返回 ()
        );
        assert_eq!(
            h.call_command("meta", &[]).unwrap(),
            serde_json::json!({ "exists": false, "size": 0 })
        );
    }

    #[test]
    fn files_quota_surfaces_as_script_err() {
        let tmp = tempfile::tempdir().unwrap();
        let h = crate::host::PluginHost::new(
            SandboxPolicy {
                max_file_bytes: 4,
                ..SandboxPolicy::default()
            },
            crate::policy::BreakerConfig::default(),
        );
        h.set_files_root(Some(tmp.path().to_path_buf()));
        h.load_source(
            MANIFEST,
            r#"
fn plugin_init() { register_command("put", "do_put"); }
fn do_put() { file_write_b64("big.bin", "aGVsbG8="); }
"#,
        )
        .unwrap();
        // hello 5 字节 > 上限 4：脚本错误带行动指引
        let err = h.call_command("put", &[]).unwrap_err();
        assert!(err.to_string().contains("单文件过大"), "{err}");
    }

    /// 未配置 files root：文件函数不注册（「没人消费宁可不存在」），
    /// 调用得到 FnMissing（权限已申请，因此不带权限提示）。
    #[test]
    fn files_functions_absent_without_root() {
        let h = crate::host::PluginHost::new(
            SandboxPolicy::default(),
            crate::policy::BreakerConfig::default(),
        );
        h.load_source(
            MANIFEST,
            r#"
fn plugin_init() { register_command("put", "do_put"); }
fn do_put() { file_write_b64("x", "aGk="); }
"#,
        )
        .unwrap();
        let err = h.call_command("put", &[]).unwrap_err().to_string();
        assert!(err.contains("file_write_b64"), "{err}");
    }

    /// 未注册导出处理器：file_copy 不存在（导出面收口），其余文件函数照常。
    #[test]
    fn file_copy_absent_without_export_handler() {
        let (h, _tmp) = host_with_files(false);
        h.call_command("put", &[]).unwrap();
        let err = h.call_command("copy", &[]).unwrap_err().to_string();
        assert!(err.contains("file_copy"), "{err}");
    }
}
