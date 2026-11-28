//! 插件存储后端抽象：`StorageStore` trait + 两个实现。
//!
//! 设计要点（为什么这么切）：
//! - **脚本 API 与配额语义不变**：`storage_*` 宿主函数与键数/值大小配额
//!   逻辑都在 `host_api` 层，本模块只换「表怎么存」。配额按序列化大小
//!   算，与后端无关，两层实现同样适用。
//! - **MemoryStore 是默认**：现网宿主（anyemu）行为零变化——内存表 +
//!   宿主自己序列化 storage.json 落盘（5s 节流）。redb 后端是 opt-in
//!   （`PluginHost::with_redb_storage`）。
//! - **RedbStore 不做内存缓存双层**：写操作即提交（每个 set 一次写事务
//!   加一次 fsync）。刻意不做「内存缓存 + 批量刷盘」的双层设计——双层
//!   会出现「谁是真源」的一致性问题（缓存与 db 各持一份，崩溃窗口内
//!   两份不一致时无从裁决）；插件存储的量级（≤几千键、值几百字节）下
//!   直接读写足够，双层的复杂度与一致性风险不值得。
//! - **键编码**：redb 不支持 `(String, String)` 复合键（`redb::Key` 只有
//!   原始类型/字节切片实现），故用 `&[u8]` 单键 + 无损长度前缀编码：
//!   `u32 BE(插件 id 字节数) ++ 插件 id UTF-8 字节 ++ 键 UTF-8 字节`。
//!   刻意不用分隔符拼接——storage 键理论上可含任意 Unicode（含 NUL 与
//!   分隔符本身），分隔符方案有歧义；长度前缀对任意输入无损。也不用
//!   String 键——长度前缀含原始字节，拼接结果不保证 UTF-8 合法。
//! - **错误策略**：脚本 API 签名（无 Result）决定本层无法把 IO 错误上抛
//!   给插件；redb 出错时降级为 no-op（get→None / set→false）并以
//!   `tracing::error!` 留痕，宿主从日志发现磁盘问题。数据丢失好过宿主
//!   panic（熔断哲学：插件永不拖垮宿主）。

use std::collections::HashMap;
use std::path::Path;

use redb::{Database, ReadableDatabase, ReadableTable, ReadableTableMetadata, TableDefinition};

/// 插件命名空间下的存储表：`(plugin_id, key) -> value`。
/// 宿主侧持久化（storage.json / redb 文件）由嵌入方负责。
pub type StorageMap = HashMap<(String, String), serde_json::Value>;

/// 宿主/引擎共享的存储句柄：`Box<dyn>` 让宿主可在运行期整体换后端
/// （restore_storage 的「整表替换」语义只对 MemoryStore 成立）。一把
/// 互斥锁盖全部插件的 KV：临界区只有一次表操作，各线程的 storage_*
/// 在这里汇合。
pub type SharedStorage = std::sync::Arc<std::sync::Mutex<Box<dyn StorageStore + Send>>>;

/// 存储后端统一接口。可变方法收 `&mut self`：调用方经 `SharedStorage`
/// 的互斥锁取用；
/// RedbStore 内部其实只需要 `&self`（redb `Database::begin_write` 收
/// `&self`），多出来的 `&mut` 只为与 MemoryStore 对齐借用纪律。
pub trait StorageStore {
    /// 读一个键；缺键返回 None（缺键与 null 值在存储层区分，host_api 层
    /// 按现语义归一化）。
    fn get(&self, ns: &(String, String)) -> Option<serde_json::Value>;
    /// 键是否存在（host_api 配额判定的第一步）。
    fn contains_key(&self, ns: &(String, String)) -> bool;
    /// 写一个键（upsert）。
    fn set(&mut self, ns: (String, String), value: serde_json::Value);
    /// 删一个键，返回是否确实存在过。
    fn delete(&mut self, ns: &(String, String)) -> bool;
    /// 某插件的全部键名（storage_keys 脚本函数用）。
    fn keys_for(&self, plugin_id: &str) -> Vec<String>;
    /// 某插件的键数（配额判定；不克隆整表）。
    fn count_keys_for(&self, plugin_id: &str) -> usize;
    /// 删除某插件的全部键，返回删除数（storage_clear / devtools 清空）。
    fn retain_plugin(&mut self, plugin_id: &str) -> usize;
    /// 全表键数。
    fn len(&self) -> usize;
    /// 是否为空（clippy len_without_is_empty 的配套；默认按 len 判）。
    fn is_empty(&self) -> bool {
        self.len() == 0
    }
    /// 整表快照（storage_snapshot：宿主落盘 / devtools 展示用）。
    fn snapshot(&self) -> StorageMap;
    /// 是否自带持久化。宿主据此决定要不要再走自己的节流落盘
    /// （durable = false 才走 flush_dirty 节流点）。
    fn is_durable(&self) -> bool;
    /// restore_storage 的「整表替换」语义是否对本后端成立。只有
    /// MemoryStore（无自带状态）返回 true——RedbStore / JsonFileStore
    /// 构造时已从自己的存储自载入，外部喂快照会把内存真源整个顶掉。
    fn supports_restore(&self) -> bool {
        false
    }
    /// 刷写脏插件（增量）：只重写有改动的插件文件，返回刷写的插件数。
    /// MemoryStore / RedbStore 无「脏文件」概念，恒为 0。
    fn flush_dirty(&mut self) -> usize {
        0
    }
    /// 全量刷写（退出路径）：所有插件文件无条件重写一遍。
    fn flush_all(&mut self) -> usize {
        0
    }
    /// 当前脏插件数（宿主可据此决定是否跳过空刷）。
    fn dirty_count(&self) -> usize {
        0
    }
    /// 彻底清空某插件：删数据文件（若有）+ 清内存 + 清脏标记，返回
    /// 清掉的键数。默认退化为 retain_plugin（只清内存表）——管理弹窗
    /// 「清空数据」走这里，JsonFileStore 覆写以连文件一起删。
    fn purge_plugin(&mut self, plugin_id: &str) -> usize {
        self.retain_plugin(plugin_id)
    }
}

// ---------------------------------------------------------------------
// MemoryStore：现有 HashMap 行为原样（默认后端）
// ---------------------------------------------------------------------

/// 现有行为的原样封装：内存 HashMap，持久化交给宿主（storage.json 节流）。
#[derive(Default)]
pub struct MemoryStore {
    map: StorageMap,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// 从既有快照构造（restore_storage 的装载路径用）。
    pub fn from_map(map: StorageMap) -> Self {
        Self { map }
    }
}

impl StorageStore for MemoryStore {
    fn get(&self, ns: &(String, String)) -> Option<serde_json::Value> {
        self.map.get(ns).cloned()
    }

    fn contains_key(&self, ns: &(String, String)) -> bool {
        self.map.contains_key(ns)
    }

    fn set(&mut self, ns: (String, String), value: serde_json::Value) {
        self.map.insert(ns, value);
    }

    fn delete(&mut self, ns: &(String, String)) -> bool {
        self.map.remove(ns).is_some()
    }

    fn keys_for(&self, plugin_id: &str) -> Vec<String> {
        self.map
            .keys()
            .filter(|(p, _)| p == plugin_id)
            .map(|(_, k)| k.clone())
            .collect()
    }

    fn count_keys_for(&self, plugin_id: &str) -> usize {
        self.map.keys().filter(|(p, _)| p == plugin_id).count()
    }

    fn retain_plugin(&mut self, plugin_id: &str) -> usize {
        let before = self.map.len();
        self.map.retain(|(p, _), _| p != plugin_id);
        before - self.map.len()
    }

    fn len(&self) -> usize {
        self.map.len()
    }

    fn snapshot(&self) -> StorageMap {
        self.map.clone()
    }

    fn is_durable(&self) -> bool {
        false
    }

    fn supports_restore(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------
// RedbStore：redb 嵌入式 KV，写操作即提交
// ---------------------------------------------------------------------

/// 表定义：`&[u8]` 键（长度前缀编码，见模块注释）+ serde_json 字节值。
const TABLE: TableDefinition<'static, &'static [u8], &'static [u8]> =
    TableDefinition::new("plugin_storage");

/// redb 打开/创建错误（保留 Display 文本即可，嵌入方一般只报给用户/日志）。
#[derive(Debug, thiserror::Error)]
#[error("redb 存储打开失败: {0}")]
pub struct PluginStorageError(#[from] redb::DatabaseError);

/// redb 持久化后端：单文件嵌入式 KV，ACID 提交。
pub struct RedbStore {
    db: Database,
}

impl RedbStore {
    /// 打开（或创建）持久化存储文件。`Database::create` 对已存在的合法
    /// 文件就是「打开」，故调用方无需区分首启与重启。
    pub fn open(path: &Path) -> Result<Self, PluginStorageError> {
        let db = Database::create(path)?;
        Ok(Self { db })
    }

    /// 开一个只读表。首次使用（还没写过）表不存在——按空表处理，不算错。
    fn read_table(
        txn: &redb::ReadTransaction,
    ) -> Option<redb::ReadOnlyTable<&'static [u8], &'static [u8]>> {
        // TableDoesNotExist = 还没有任何插件写过存储，视为空表
        txn.open_table(TABLE).ok()
    }
}

/// `(plugin_id, key)` → redb 单键的无损编码：`u32 BE(len(plugin_id)) ++
/// plugin_id 字节 ++ key 字节`。解码按长度切分，任意 Unicode / NUL 无歧义。
fn encode_key(ns: &(String, String)) -> Vec<u8> {
    let (p, k) = (&ns.0, &ns.1);
    let plen = p.len() as u32;
    let mut buf = Vec::with_capacity(4 + p.len() + k.len());
    buf.extend_from_slice(&plen.to_be_bytes());
    buf.extend_from_slice(p.as_bytes());
    buf.extend_from_slice(k.as_bytes());
    buf
}

/// 编码的逆变换。返回 None = 表内容被外部工具改坏（编码只产出合法
/// UTF-8 拼接），调用方跳过该键。
fn decode_key(bytes: &[u8]) -> Option<(String, String)> {
    if bytes.len() < 4 {
        return None;
    }
    let plen = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) as usize;
    if bytes.len() < 4 + plen {
        return None;
    }
    let p = std::str::from_utf8(&bytes[4..4 + plen]).ok()?;
    let k = std::str::from_utf8(&bytes[4 + plen..]).ok()?;
    Some((p.to_string(), k.to_string()))
}

impl StorageStore for RedbStore {
    fn get(&self, ns: &(String, String)) -> Option<serde_json::Value> {
        let txn = self.db.begin_read().ok()?;
        let table = Self::read_table(&txn)?;
        let guard = table.get(encode_key(ns).as_slice()).ok()??;
        match serde_json::from_slice(guard.value()) {
            Ok(v) => Some(v),
            // 值损坏（手工改文件等）：跳过并警告，不拖垮读取路径
            Err(e) => {
                tracing::warn!(target: "pluginkit", "redb 值反序列化失败 {ns:?}: {e}");
                None
            }
        }
    }

    fn contains_key(&self, ns: &(String, String)) -> bool {
        let Some(txn) = self.db.begin_read().ok() else {
            return false;
        };
        let Some(table) = Self::read_table(&txn) else {
            return false;
        };
        table
            .get(encode_key(ns).as_slice())
            .is_ok_and(|g| g.is_some())
    }

    fn set(&mut self, ns: (String, String), value: serde_json::Value) {
        let bytes = match serde_json::to_vec(&value) {
            Ok(b) => b,
            Err(e) => {
                // serde_json 序列化 serde_json::Value 理论上不会失败
                // （非字符串键等已在 Value 层归一），防御性留痕
                tracing::error!(target: "pluginkit", "redb 值序列化失败（写入被丢弃）: {e}");
                return;
            }
        };
        let txn = match self.db.begin_write() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(target: "pluginkit", "redb 写事务开启失败（写入被丢弃）: {e}");
                return;
            }
        };
        {
            let mut table = match txn.open_table(TABLE) {
                Ok(t) => t,
                Err(e) => {
                    tracing::error!(target: "pluginkit", "redb 打开表失败（写入被丢弃）: {e}");
                    return;
                }
            };
            if let Err(e) = table.insert(encode_key(&ns).as_slice(), bytes.as_slice()) {
                tracing::error!(target: "pluginkit", "redb 写入失败（数据未落盘）: {e}");
                // table/txn 在此 drop：未 commit 的写事务被 redb 回滚
                return;
            }
        }
        if let Err(e) = txn.commit() {
            tracing::error!(target: "pluginkit", "redb 提交失败（数据未落盘）: {e}");
        }
    }

    fn delete(&mut self, ns: &(String, String)) -> bool {
        let txn = match self.db.begin_write() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(target: "pluginkit", "redb 写事务开启失败（删除未生效）: {e}");
                return false;
            }
        };
        let mut removed = false;
        {
            let mut table = match txn.open_table(TABLE) {
                Ok(t) => t,
                // 表不存在 = 键必然不存在，不算错
                Err(_) => return false,
            };
            match table.remove(encode_key(ns).as_slice()) {
                Ok(Some(_)) => removed = true,
                Ok(None) => {}
                Err(e) => {
                    tracing::error!(target: "pluginkit", "redb 删除失败: {e}");
                }
            }
        }
        match txn.commit() {
            Ok(()) => removed,
            Err(e) => {
                tracing::error!(target: "pluginkit", "redb 提交失败（删除未生效）: {e}");
                false
            }
        }
    }

    fn keys_for(&self, plugin_id: &str) -> Vec<String> {
        let Some(txn) = self.db.begin_read().ok() else {
            return Vec::new();
        };
        let Some(table) = Self::read_table(&txn) else {
            return Vec::new();
        };
        table
            .iter()
            .map(|rows| {
                rows.filter_map(|row| {
                    let (k, _) = row.ok()?;
                    let (p, key) = decode_key(k.value())?;
                    (p == plugin_id).then_some(key)
                })
                .collect()
            })
            .unwrap_or_default()
    }

    fn count_keys_for(&self, plugin_id: &str) -> usize {
        self.keys_for(plugin_id).len()
    }

    fn retain_plugin(&mut self, plugin_id: &str) -> usize {
        let txn = match self.db.begin_write() {
            Ok(t) => t,
            Err(e) => {
                tracing::error!(target: "pluginkit", "redb 写事务开启失败（清空未生效）: {e}");
                return 0;
            }
        };
        let mut table = match txn.open_table(TABLE) {
            Ok(t) => t,
            Err(_) => return 0,
        };
        // 单个写事务内先收集后删：要么全清要么不动（devtools「清空」的
        // 原子性直觉），也避免边迭代边删的游标失效问题。
        let keys: Vec<Vec<u8>> = match table.iter() {
            Ok(rows) => rows
                .filter_map(|row| {
                    let (k, _) = row.ok()?;
                    let raw = k.value();
                    decode_key(raw).filter(|(p, _)| p == plugin_id)?;
                    Some(raw.to_vec())
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        let mut removed = 0;
        for k in &keys {
            if table.remove(k.as_slice()).is_ok() {
                removed += 1;
            }
        }
        drop(table);
        match txn.commit() {
            Ok(()) => removed,
            Err(e) => {
                tracing::error!(target: "pluginkit", "redb 提交失败（清空未生效）: {e}");
                0
            }
        }
    }

    fn len(&self) -> usize {
        let Some(txn) = self.db.begin_read().ok() else {
            return 0;
        };
        let Some(table) = Self::read_table(&txn) else {
            return 0;
        };
        table.len().unwrap_or(0) as usize
    }

    fn snapshot(&self) -> StorageMap {
        let mut map = StorageMap::new();
        let Some(txn) = self.db.begin_read().ok() else {
            return map;
        };
        let Some(table) = Self::read_table(&txn) else {
            return map;
        };
        if let Ok(rows) = table.iter() {
            for row in rows {
                let Ok((k, v)) = row else { continue };
                let Some(ns) = decode_key(k.value()) else {
                    continue;
                };
                match serde_json::from_slice(v.value()) {
                    Ok(val) => {
                        map.insert(ns, val);
                    }
                    Err(e) => {
                        tracing::warn!(target: "pluginkit", "redb 快照跳过损坏值 {ns:?}: {e}");
                    }
                }
            }
        }
        map
    }

    fn is_durable(&self) -> bool {
        true
    }
}

// ---------------------------------------------------------------------
// JsonFileStore：每插件一个 JSON 文件（kv/<id>.json），内存速度 + 批量刷盘
// ---------------------------------------------------------------------

/// 第三后端：每插件一个 `{key: value}` JSON 文件（文件名 stem = 插件 id）。
///
/// 与 RedbStore 的取舍差异（为什么两后端并存）：
/// - **单插件损坏半径**：redb 单文件数据库一旦损坏全体插件遭殃；
///   JsonFileStore 一插件一文件，坏一个只丢一个（且旧文件不动，可手工救）。
/// - **内存速度 + 宿主节流批量刷盘**：redb 每个 set 一次写事务 + fsync；
///   JsonFileStore 写操作只改内存并标脏，宿主在节流点（如 5s）调
///   `flush_dirty()` 增量刷盘——O(脏插件) 而非 O(全表)。代价是崩溃窗口
///   内最近几秒的写入会丢（is_durable() = false，宿主须在节流点与退出
///   时 flush）；插件 KV 是可重建的偏好/缓存类数据，这个代价可接受。
/// - **文件内容就是裸 `{key: value}`**：单插件单文件，不需要共享文件的
///   `plugin\u{1}key` 拼键前缀，键名保持原样（任意 Unicode / NUL 均为
///   合法 JSON 键，serde_json 无损往返）。
///
/// 插件 id 是 manifest 校验过的 slug（小写字母/数字/-/_），直接做文件名
/// 安全；脏标记按插件 id 记录，flush 只重写脏文件（其他文件 mtime 不动）。
pub struct JsonFileStore {
    root: std::path::PathBuf,
    /// 内存即真源：插件 id → 键值表。文件只是内存的刷盘产物。
    plugins: HashMap<String, serde_json::Map<String, serde_json::Value>>,
    /// 脏插件集合（set/delete/retain/purge 标记；flush 成功后清除）。
    dirty: std::collections::BTreeSet<String>,
}

impl JsonFileStore {
    /// 扫描 root 下 `*.json` 逐个载入内存（stem = 插件 id）。单文件解析
    /// 失败只跳过该插件并 warn——单插件损坏半径就是这里的体现，坏文件
    /// 留在磁盘上不动，用户可手工 salvage。root 不可创建时报错给调用方
    /// （磁盘问题要在启动期暴露）。
    pub fn open(root: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(root)?;
        let mut plugins = HashMap::new();
        for entry in std::fs::read_dir(root)?.flatten() {
            let path = entry.path();
            // 只认 *.json（原子写途经的 .tmp 不在扫描面内）；stem = 插件 id
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let text = match std::fs::read_to_string(&path) {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!(
                        target: "pluginkit",
                        "插件存储文件 {stem}.json 读取失败（跳过，文件保留）: {e}"
                    );
                    continue;
                }
            };
            match serde_json::from_str::<serde_json::Map<String, serde_json::Value>>(&text) {
                Ok(map) => {
                    plugins.insert(stem.to_string(), map);
                }
                Err(e) => {
                    tracing::warn!(
                        target: "pluginkit",
                        "插件存储文件 {stem}.json 解析失败（跳过，文件保留待手工处理）: {e}"
                    );
                }
            }
        }
        Ok(Self {
            root: root.to_path_buf(),
            plugins,
            dirty: Default::default(),
        })
    }

    /// 单插件文件的原子写（tmp + rename，换 inode——覆盖写中途崩溃会截断
    /// 文件，rename 原子替换保证读者看到的要么是旧版要么是新版）。键空了
    /// 直接删文件（不留 `{}` 空壳）。
    fn write_plugin_file(
        &self,
        plugin_id: &str,
        map: &serde_json::Map<String, serde_json::Value>,
    ) -> std::io::Result<()> {
        let path = self.root.join(format!("{plugin_id}.json"));
        if map.is_empty() {
            // NotFound = 文件本来就不存在，删无可删不算错
            match std::fs::remove_file(&path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        } else {
            let json = serde_json::to_string(map).expect("serde_json::Map 序列化不会失败");
            let tmp = self.root.join(format!("{plugin_id}.json.tmp"));
            std::fs::write(&tmp, json)?;
            std::fs::rename(&tmp, &path)
        }
    }
}

impl StorageStore for JsonFileStore {
    fn get(&self, ns: &(String, String)) -> Option<serde_json::Value> {
        self.plugins.get(&ns.0)?.get(&ns.1).cloned()
    }

    fn contains_key(&self, ns: &(String, String)) -> bool {
        self.plugins
            .get(&ns.0)
            .is_some_and(|m| m.contains_key(&ns.1))
    }

    fn set(&mut self, ns: (String, String), value: serde_json::Value) {
        self.plugins
            .entry(ns.0.clone())
            .or_default()
            .insert(ns.1, value);
        self.dirty.insert(ns.0);
    }

    fn delete(&mut self, ns: &(String, String)) -> bool {
        let removed = self
            .plugins
            .get_mut(&ns.0)
            .is_some_and(|m| m.remove(&ns.1).is_some());
        if removed {
            self.dirty.insert(ns.0.clone());
        }
        removed
    }

    fn keys_for(&self, plugin_id: &str) -> Vec<String> {
        self.plugins
            .get(plugin_id)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default()
    }

    fn count_keys_for(&self, plugin_id: &str) -> usize {
        self.plugins.get(plugin_id).map_or(0, serde_json::Map::len)
    }

    fn retain_plugin(&mut self, plugin_id: &str) -> usize {
        let Some(m) = self.plugins.get_mut(plugin_id) else {
            return 0;
        };
        let before = m.len();
        m.clear();
        if before > 0 {
            self.dirty.insert(plugin_id.to_string());
        }
        before
    }

    fn len(&self) -> usize {
        self.plugins.values().map(serde_json::Map::len).sum()
    }

    fn snapshot(&self) -> StorageMap {
        self.plugins
            .iter()
            .flat_map(|(p, m)| {
                m.iter()
                    .map(move |(k, v)| ((p.clone(), k.clone()), v.clone()))
            })
            .collect()
    }

    fn is_durable(&self) -> bool {
        false
    }

    fn flush_dirty(&mut self) -> usize {
        let ids: Vec<String> = self.dirty.iter().cloned().collect();
        let mut flushed = 0;
        for id in ids {
            match self.plugins.get(&id) {
                Some(m) => match self.write_plugin_file(&id, m) {
                    Ok(()) => {
                        self.dirty.remove(&id);
                        flushed += 1;
                    }
                    Err(e) => tracing::error!(
                        target: "pluginkit",
                        "插件 {id} 存储文件刷盘失败（保持脏标记下次重试）: {e}"
                    ),
                },
                // 内存表已无此插件（purge 后残留的脏标记）：清标记即可
                None => {
                    self.dirty.remove(&id);
                }
            }
        }
        flushed
    }

    fn flush_all(&mut self) -> usize {
        let ids: Vec<String> = self.plugins.keys().cloned().collect();
        let mut flushed = 0;
        for id in ids {
            let m = &self.plugins[&id];
            if self.write_plugin_file(&id, m).is_ok() {
                self.dirty.remove(&id);
                flushed += 1;
            } else {
                tracing::error!(target: "pluginkit", "插件 {id} 存储文件全量刷盘失败");
            }
        }
        flushed
    }

    fn dirty_count(&self) -> usize {
        self.dirty.len()
    }

    /// 删文件 + 清内存 + 清脏标记（文件删除即时生效，无需等节流点）。
    fn purge_plugin(&mut self, plugin_id: &str) -> usize {
        let removed = self.retain_plugin(plugin_id);
        self.plugins.remove(plugin_id);
        self.dirty.remove(plugin_id);
        // 文件删除失败只留痕：内存已清，重开进程文件会被重新载入——
        // 下次「清空数据」可再删，不阻塞 UI 动作。
        let path = self.root.join(format!("{plugin_id}.json"));
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            tracing::error!(target: "pluginkit", "插件 {plugin_id} 存储文件删除失败: {e}");
        }
        removed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ns(p: &str, k: &str) -> (String, String) {
        (p.to_string(), k.to_string())
    }

    /// 键编码：任意 Unicode / NUL / 超长键无损往返，且拆分无歧义。
    #[test]
    fn key_encoding_lossless() {
        let cases = vec![
            ns("demo", "普通键"),
            ns("demo", "nul\u{0}key"),
            ns("plug:with:colons", "sep|like|key"),
            ns("demo", "x".repeat(128).as_str()),
            ns("😀🚀", "emoji🔑"),
        ];
        for c in cases {
            let enc = encode_key(&c);
            assert_eq!(decode_key(&enc).as_ref(), Some(&c));
        }
        // 不同 (plugin_id, key) 拆分不会编码出同一个字节串
        let a = encode_key(&ns("ab", "cd"));
        let b = encode_key(&ns("abc", "d"));
        assert_ne!(a, b);
    }

    /// 两后端同一操作序列 → 快照逐键相等（一致性契约）。
    #[test]
    fn backends_agree_on_same_ops() {
        let tmp = tempfile::tempdir().unwrap();
        let mut memory = MemoryStore::new();
        let mut redb = RedbStore::open(&tmp.path().join("s.redb")).unwrap();
        let ops: Vec<((String, String), serde_json::Value)> = vec![
            (ns("p1", "a"), serde_json::json!({"n": 1})),
            (ns("p1", "b"), serde_json::json!("文本")),
            (ns("p2", "a"), serde_json::json!([1, 2])),
            (ns("p1", "c"), serde_json::json!(null)),
        ];
        for (k, v) in &ops {
            memory.set(k.clone(), v.clone());
            redb.set(k.clone(), v.clone());
        }
        assert_eq!(memory.delete(&ns("p1", "a")), redb.delete(&ns("p1", "a")));
        assert_eq!(
            memory.retain_plugin("p1"),
            redb.retain_plugin("p1"),
            "retain 数应一致"
        );
        assert_eq!(memory.snapshot(), redb.snapshot());
        assert_eq!(memory.len(), redb.len());
        // 特殊键在 RedbStore 下的往返无损（NUL / emoji / 128B 超长）
        let weird = [
            ns("p3", "a\u{0}b"),
            ns("p3", "😀🚀🔑"),
            ns("p3", "k".repeat(128).as_str()),
            ns("p3\u{0}x", "v"),
        ];
        for k in &weird {
            redb.set(k.clone(), serde_json::json!("roundtrip"));
            assert_eq!(
                redb.get(k),
                Some(serde_json::json!("roundtrip")),
                "键 {k:?} 往返"
            );
        }
        // "p3\u{0}x" 是另一个插件命名空间（名字本身含 NUL），不计入 p3
        assert_eq!(redb.keys_for("p3").len(), 3);
        assert_eq!(redb.keys_for("p3\u{0}x").len(), 1);
    }

    /// RedbStore 持久化：drop 后重新打开数据仍在（ACID 提交语义验证）。
    #[test]
    fn redb_reopen_preserves_data() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("s.redb");
        {
            let mut store = RedbStore::open(&path).unwrap();
            assert_eq!(store.len(), 0);
            store.set(ns("p1", "keep"), serde_json::json!({"ok": true}));
            assert!(!store.delete(&ns("p1", "gone")));
            assert_eq!(store.retain_plugin("p1"), 1);
            assert!(store.is_durable());
        }
        let mut store = RedbStore::open(&path).unwrap();
        assert_eq!(store.get(&ns("p1", "keep")), None); // 上面的 retain 清掉了
        store.set(ns("p1", "keep"), serde_json::json!({"ok": true}));
        drop(store);
        let store = RedbStore::open(&path).unwrap();
        assert_eq!(
            store.get(&ns("p1", "keep")),
            Some(serde_json::json!({"ok": true}))
        );
        assert_eq!(store.len(), 1);
    }

    // -----------------------------------------------------------------
    // JsonFileStore
    // -----------------------------------------------------------------

    /// 三后端同一操作序列 → 快照/键数/配额判定逐项相等（一致性契约对
    /// JsonFileStore 的扩展：MemoryStore 为基准，redb 与 json 都对齐）。
    #[test]
    fn json_store_agrees_with_other_backends() {
        let tmp = tempfile::tempdir().unwrap();
        let mut memory = MemoryStore::new();
        let mut redb = RedbStore::open(&tmp.path().join("s.redb")).unwrap();
        let mut json = JsonFileStore::open(&tmp.path().join("kv")).unwrap();
        let ops: Vec<((String, String), serde_json::Value)> = vec![
            (ns("p1", "a"), serde_json::json!({"n": 1})),
            (ns("p1", "b"), serde_json::json!("文本")),
            (ns("p2", "a"), serde_json::json!([1, 2, {"x": null}])),
            (ns("p1", "c"), serde_json::json!(null)),
        ];
        for (k, v) in &ops {
            memory.set(k.clone(), v.clone());
            redb.set(k.clone(), v.clone());
            json.set(k.clone(), v.clone());
        }
        assert!(json.contains_key(&ns("p1", "a")));
        assert!(!json.contains_key(&ns("p1", "zz")));
        assert_eq!(json.keys_for("p1").len(), memory.keys_for("p1").len());
        // 配额判定第一步（count_keys_for）参数化对齐
        assert_eq!(json.count_keys_for("p1"), memory.count_keys_for("p1"));
        assert_eq!(json.count_keys_for("missing"), 0);
        assert_eq!(json.delete(&ns("p1", "a")), memory.delete(&ns("p1", "a")));
        assert!(redb.delete(&ns("p1", "a")));
        assert_eq!(
            json.retain_plugin("p2"),
            memory.retain_plugin("p2"),
            "retain 数应一致"
        );
        assert_eq!(redb.retain_plugin("p2"), 1);
        json.flush_dirty();
        assert_eq!(
            json.snapshot(),
            memory.snapshot(),
            "json 与 memory 快照一致"
        );
        assert_eq!(json.snapshot(), redb.snapshot(), "json 与 redb 快照一致");
        assert_eq!(json.len(), memory.len());
    }

    /// 特殊键无损：NUL / emoji / 分隔符样键在 JSON 对象键里原样往返
    ///（文件格式不需要转义层——JSON 键本身就是任意字符串）。
    #[test]
    fn json_store_special_keys_lossless() {
        let tmp = tempfile::tempdir().unwrap();
        let mut store = JsonFileStore::open(&tmp.path().join("kv")).unwrap();
        let weird = [
            ns("p1", "a\u{0}b"),
            ns("p1", "😀🚀🔑"),
            ns("p1", "sep\u{1}like\u{1}key"),
            ns("p1", "k".repeat(200).as_str()),
        ];
        for k in &weird {
            store.set(k.clone(), serde_json::json!("v"));
            assert_eq!(store.get(k), Some(serde_json::json!("v")));
        }
        store.flush_dirty();
        drop(store);
        let store = JsonFileStore::open(&tmp.path().join("kv")).unwrap();
        for k in &weird {
            assert_eq!(store.get(k), Some(serde_json::json!("v")), "重开后 {k:?}");
        }
    }

    /// 只重写脏插件文件：set p1 后 flush_dirty，p2 文件 mtime 不变。
    #[test]
    fn json_store_flush_only_rewrites_dirty_plugins() {
        let tmp = tempfile::tempdir().unwrap();
        let kv = tmp.path().join("kv");
        let mut store = JsonFileStore::open(&kv).unwrap();
        store.set(ns("p2", "keep"), serde_json::json!(1));
        store.flush_dirty();
        let p2_path = kv.join("p2.json");
        let mtime_before = std::fs::metadata(&p2_path).unwrap().modified().unwrap();
        // p1 写入并刷盘；p2 未动
        store.set(ns("p1", "x"), serde_json::json!(2));
        assert_eq!(store.dirty_count(), 1);
        assert_eq!(store.flush_dirty(), 1, "只刷 p1 一个文件");
        assert_eq!(store.dirty_count(), 0);
        let mtime_after = std::fs::metadata(&p2_path).unwrap().modified().unwrap();
        assert_eq!(mtime_before, mtime_after, "未脏的 p2 文件不应被重写");
        // 空刷：无脏时 flush_dirty 返回 0
        assert_eq!(store.flush_dirty(), 0);
    }

    /// 键清空删文件 + 无 .tmp 残留 + purge 删文件清内存。
    #[test]
    fn json_store_purge_and_no_tmp_residue() {
        let tmp = tempfile::tempdir().unwrap();
        let kv = tmp.path().join("kv");
        let p1_path = kv.join("p1.json");
        let mut store = JsonFileStore::open(&kv).unwrap();
        store.set(ns("p1", "a"), serde_json::json!(1));
        store.flush_dirty();
        assert!(p1_path.exists());
        // 逐键删空 → flush 后文件删除（不留空壳 JSON）
        assert!(store.delete(&ns("p1", "a")));
        store.flush_dirty();
        assert!(!p1_path.exists(), "键清空后文件应删除");
        // 再写 + purge：文件删除、内存清空、脏标记清除
        store.set(ns("p1", "b"), serde_json::json!(2));
        store.set(ns("p9", "c"), serde_json::json!(3));
        assert_eq!(store.purge_plugin("p1"), 1, "purge 返回清掉的键数");
        assert!(!p1_path.exists());
        assert_eq!(store.get(&ns("p1", "b")), None);
        assert_eq!(store.keys_for("p1").len(), 0);
        assert_eq!(store.dirty_count(), 1, "p9 仍脏，p1 脏标记已随 purge 清除");
        store.flush_all();
        // 原子写不留 .tmp 残留
        let residue: Vec<_> = std::fs::read_dir(&kv)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.path().extension().is_some_and(|x| x == "tmp"))
            .collect();
        assert!(residue.is_empty(), "不应有 .tmp 残留: {residue:?}");
        // purge 不存在的插件：no-op 返回 0
        assert_eq!(store.purge_plugin("ghost"), 0);
    }

    /// 跨进程重开（drop 后再 open）：数据仍在、非 json 文件被忽略、
    /// 坏文件跳过不拖垮整个 store（单插件损坏半径）。
    #[test]
    fn json_store_reopen_and_corrupt_isolation() {
        let tmp = tempfile::tempdir().unwrap();
        let kv = tmp.path().join("kv");
        {
            let mut store = JsonFileStore::open(&kv).unwrap();
            assert!(!store.is_durable(), "JsonFileStore 须宿主节流刷盘");
            assert!(!store.supports_restore(), "构造时自载入，restore 不适用");
            store.set(ns("p1", "keep"), serde_json::json!({"ok": true}));
            store.set(ns("p2", "k2"), serde_json::json!([1]));
            store.flush_dirty();
        }
        // 手工放一个坏文件 + 一个无关文件（都不应影响其他插件载入）
        std::fs::write(kv.join("broken.json"), "{not json").unwrap();
        std::fs::write(kv.join("notes.txt"), "ignored").unwrap();
        let store = JsonFileStore::open(&kv).unwrap();
        assert_eq!(
            store.get(&ns("p1", "keep")),
            Some(serde_json::json!({"ok": true}))
        );
        assert_eq!(store.get(&ns("p2", "k2")), Some(serde_json::json!([1])));
        assert_eq!(store.count_keys_for("broken"), 0, "坏文件跳过");
    }

    /// 裸 `{key: value}` 文件格式（迁移写入方依赖的形态）：flush 后文件
    /// 内容无 plugin 前缀包裹。
    #[test]
    fn json_store_file_format_is_bare_map() {
        let tmp = tempfile::tempdir().unwrap();
        let kv = tmp.path().join("kv");
        let mut store = JsonFileStore::open(&kv).unwrap();
        store.set(ns("demo", "count"), serde_json::json!(42));
        store.flush_dirty();
        let text = std::fs::read_to_string(kv.join("demo.json")).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed["count"], serde_json::json!(42));
    }
}
