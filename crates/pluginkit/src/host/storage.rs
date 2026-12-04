//! 插件存储与 `[[config]]` 配置的宿主侧读写接口（快照、回滚、刷盘、清理）。

use super::*;

impl PluginHost {
    /// 存储是否自带持久化（redb = true）。宿主据此决定要不要再走自己的
    /// storage.json 节流落盘（durable = false 才落）。
    pub fn storage_is_durable(&self) -> bool {
        lock(&self.handles.storage).is_durable()
    }

    /// 插件存储快照（嵌入方负责持久化）。files 能力域**不在快照内**：
    /// 文件本来就在磁盘上（`set_files_root` 的根目录下按插件 id 分目录），
    /// 宿主自查 root 即可，无需二次搬运。
    pub fn storage_snapshot(&self) -> HashMap<(String, String), serde_json::Value> {
        lock(&self.handles.storage).snapshot()
    }

    /// 单插件存储键数（UI 展示用；不克隆整表）。
    pub fn storage_key_count(&self, plugin_id: &str) -> usize {
        lock(&self.handles.storage).count_keys_for(plugin_id)
    }

    /// 恢复持久化的插件存储（宿主启动装载落盘数据）。加载插件前调用。
    /// 仅对 MemoryStore 成立——RedbStore / JsonFileStore 构造时已从自己
    /// 的存储自载入，「恢复」语义不适用（外部喂快照会把内存真源整个顶
    /// 掉），no-op + 警告。若要把旧格式数据迁进来，请显式逐键 set，让
    /// 数据走后端自己的提交路径。
    pub fn restore_storage(&self, map: HashMap<(String, String), serde_json::Value>) {
        let restorable = lock(&self.handles.storage).supports_restore();
        if !restorable {
            tracing::warn!(
                target: "pluginkit",
                "restore_storage 在自载入后端（redb / 按插件分文件）下是 no-op：数据已在后端存储中"
            );
            return;
        }
        *lock(&self.handles.storage) = Box::new(MemoryStore::from_map(map));
    }

    /// 刷写脏插件的存储文件（JsonFileStore 增量刷盘；其余后端恒 0）。
    /// 宿主节流点（如每 5s）调用——成本 O(脏插件) 而非 O(全表)。
    pub fn storage_flush_dirty(&self) -> usize {
        lock(&self.handles.storage).flush_dirty()
    }

    /// 全量刷写存储文件（退出路径）。
    pub fn storage_flush_all(&self) -> usize {
        lock(&self.handles.storage).flush_all()
    }

    /// 当前脏插件数（宿主可据此跳过空刷）。
    pub fn storage_dirty_count(&self) -> usize {
        lock(&self.handles.storage).dirty_count()
    }

    /// 某插件的全部 storage 键值，按键名排序（存储检查器列表）。
    pub fn plugin_storage(&self, plugin_id: &str) -> Vec<(String, serde_json::Value)> {
        let mut v: Vec<_> = lock(&self.handles.storage)
            .snapshot()
            .into_iter()
            .filter(|(k, _)| k.0 == plugin_id)
            .map(|(k, val)| (k.1, val))
            .collect();
        v.sort_by(|a, b| a.0.cmp(&b.0));
        v
    }

    /// 把某插件的存储整体换成 `rows`：先清空该插件的键，再逐键写入，走
    /// 后端自己的提交路径（对任何存储后端都成立）。覆盖安装回滚时用它
    /// 撤掉新版本 `plugin_migrate` 的改动；宿主导入、撤销也可以用。
    pub fn replace_plugin_storage(&self, plugin_id: &str, rows: Vec<(String, serde_json::Value)>) {
        let mut store = lock(&self.handles.storage);
        store.retain_plugin(plugin_id);
        for (key, value) in rows {
            store.set((plugin_id.to_string(), key), value);
        }
    }

    /// 删除某插件的一个 storage 键（存储检查器逐键删除）。
    /// 返回是否确实删除。
    pub fn delete_storage_key(&self, plugin_id: &str, key: &str) -> bool {
        lock(&self.handles.storage).delete(&(plugin_id.to_string(), key.to_string()))
    }

    /// 清空某插件全部 storage，返回删除的键数。
    pub fn clear_plugin_storage(&self, plugin_id: &str) -> usize {
        lock(&self.handles.storage).retain_plugin(plugin_id)
    }

    /// 彻底清空某插件：删 KV 数据文件（JsonFileStore 下连文件一起删）+
    /// 清内存 + 清脏标记，返回清掉的键数。管理弹窗「清空数据」的 KV 半边；
    /// 数据目录（files/cache 产物）由嵌入方自行删——core 不知道 root 布局。
    pub fn purge_plugin_storage(&self, plugin_id: &str) -> usize {
        lock(&self.handles.storage).purge_plugin(plugin_id)
    }

    // ---- 配置（[[config]] schema）宿主侧读写 ----

    /// 某配置键的当前值：未写入过 → 返回声明默认值。键未声明返回 None。
    /// 宿主设置界面的数据源（脚本侧 config_get 同语义）。
    pub fn config_value_of(&self, plugin_id: &str, key: &str) -> Option<serde_json::Value> {
        let manifest = self.manifest_of(plugin_id)?;
        let item = manifest.config.iter().find(|i| i.key == key)?;
        Some(crate::config::read(
            &self.handles.storage,
            &self.handles.secret_store,
            plugin_id,
            item,
        ))
    }

    /// 全部已声明配置键的当前值（未写入的回默认值），按声明顺序。
    /// 宿主设置界面一次拉全量。
    pub fn config_all_of(&self, plugin_id: &str) -> Vec<(String, serde_json::Value)> {
        let Some(items) = self.manifest_of(plugin_id).map(|m| m.config.clone()) else {
            return Vec::new();
        };
        items
            .iter()
            .filter_map(|item| {
                self.config_value_of(plugin_id, &item.key)
                    .map(|v| (item.key.clone(), v))
            })
            .collect()
    }

    /// 宿主设置界面写入一个配置值（脚本侧 config_set 同一条校验路径：
    /// 键必须在 [[config]] 声明、类型/界/枚举校验通过）。`config_changed`
    /// 是定向事件：写入后用
    /// `call_hook_to(plugin_id, "config_changed", …)` 回投，让插件实时感知。
    pub fn config_set_value(
        &self,
        plugin_id: &str,
        key: &str,
        value: serde_json::Value,
    ) -> Result<(), String> {
        let Some(item) = self
            .manifest_of(plugin_id)
            .and_then(|m| m.config.iter().find(|i| i.key == key).cloned())
        else {
            return Err(format!(
                "config_set_value: 插件 {plugin_id} 未声明配置键 {key:?}"
            ));
        };
        crate::config::validate_value(&item, &value)?;
        crate::config::write(
            &self.handles.storage,
            &self.handles.secret_store,
            plugin_id,
            &item,
            value,
        )
    }

    /// 恢复某插件全部声明配置键的默认值，返回删除的写入数（0 = 本就
    /// 全是默认）。设置界面「恢复默认」按钮。
    pub fn config_reset(&self, plugin_id: &str) -> usize {
        let Some(items) = self.manifest_of(plugin_id).map(|m| m.config.clone()) else {
            return 0;
        };
        items
            .iter()
            .filter(|item| {
                crate::config::delete(
                    &self.handles.storage,
                    &self.handles.secret_store,
                    plugin_id,
                    item,
                )
            })
            .count()
    }

    /// 换密钥（`type = "secret"` 的配置项）的保管后端：宿主接系统钥匙串、
    /// 加密文件之类，见 [`crate::config::SecretStore`]。此前的密钥写在插件
    /// KV 存储里，这次一并搬进新后端；搬到一半出错时返回错误，搬过去的
    /// 已经生效，剩下的还在 KV 里。之后所有密钥的读写都走新后端，对已加载
    /// 的插件立即生效，不用重建引擎。
    pub fn set_secret_store(
        &self,
        store: Arc<dyn crate::config::SecretStore>,
    ) -> Result<(), String> {
        *lock_write(&self.handles.secret_store) = Some(Arc::clone(&store));
        let stored: Vec<((String, String), serde_json::Value)> = lock(&self.handles.storage)
            .snapshot()
            .into_iter()
            .filter(|((_, storage_key), _)| crate::config::is_secret_storage_key(storage_key))
            .collect();
        for (namespace, value) in stored {
            let value = value.as_str().unwrap_or_default().to_string();
            store
                .set(
                    &namespace.0,
                    crate::config::config_key_of(&namespace.1),
                    &value,
                )
                .map_err(|e| {
                    format!(
                        "密钥搬进新后端失败（{} / {}）: {e}",
                        namespace.0, namespace.1
                    )
                })?;
            lock(&self.handles.storage).delete(&namespace);
        }
        Ok(())
    }
}
