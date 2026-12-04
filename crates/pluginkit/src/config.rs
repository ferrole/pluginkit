//! 插件配置值层：schema 值校验 + 存储键前缀 + 默认值导出。
//!
//! 清单（`[[config]]`）声明 schema，见 [`crate::manifest::ConfigItem`]；
//! 本模块管运行期的值：脚本 `config_set` 与宿主设置界面的写入都经
//! [`validate_value`] 过一遍。普通配置落在插件私有 KV 存储的保留前缀
//! `cfg.` 下；`type = "secret"` 的密钥只经 [`SecretStore`] 进出，宿主没
//! 注入时同样落 KV（保留前缀 `sec.`，明文）。

use std::sync::{Arc, RwLock};

use serde_json::Value;

use crate::manifest::{ConfigItem, ConfigType};
use crate::plugin::{lock, lock_read};
use crate::storage::SharedStorage;

/// KV 存储里配置键的保留前缀。
pub const CONFIG_KEY_PREFIX: &str = "cfg.";
/// KV 存储里密钥配置键的保留前缀（宿主没注入 [`SecretStore`] 时用）。
pub const SECRET_KEY_PREFIX: &str = "sec.";

/// 配置键 → KV 存储键。
pub fn storage_key(key: &str) -> String {
    format!("{CONFIG_KEY_PREFIX}{key}")
}

/// 密钥配置键 → KV 存储键。
pub fn secret_storage_key(key: &str) -> String {
    format!("{SECRET_KEY_PREFIX}{key}")
}

/// 这个配置项在 KV 存储里的键：密钥用 `sec.` 前缀，其余用 `cfg.`。
pub fn storage_key_of(item: &ConfigItem) -> String {
    match item.kind {
        ConfigType::Secret => secret_storage_key(&item.key),
        _ => storage_key(&item.key),
    }
}

/// KV 存储键是否是配置键（普通配置或密钥）。
pub fn is_config_storage_key(storage_key: &str) -> bool {
    storage_key.starts_with(CONFIG_KEY_PREFIX) || is_secret_storage_key(storage_key)
}

/// KV 存储键是否是密钥配置键：存储检查器、导出界面据此打码。
pub fn is_secret_storage_key(storage_key: &str) -> bool {
    storage_key.starts_with(SECRET_KEY_PREFIX)
}

/// 从 KV 存储键还原配置键（`cfg.columns` / `sec.api_key` → 去掉前缀）。
pub fn config_key_of(storage_key: &str) -> &str {
    storage_key
        .strip_prefix(CONFIG_KEY_PREFIX)
        .or_else(|| storage_key.strip_prefix(SECRET_KEY_PREFIX))
        .unwrap_or(storage_key)
}

/// 密钥的保管后端：宿主接系统钥匙串、加密文件之类。pluginkit 不规定
/// 怎么加密，只保证 `type = "secret"` 的配置值不经过别的路径；没注入时
/// 密钥落在插件 KV 存储里，和普通 storage 一样是明文。三个方法在脚本的
/// `config_*` 调用里同步执行，不要慢。
pub trait SecretStore: Send + Sync {
    /// 写入或覆盖；出错时原值不动，返回原因。
    fn set(&self, plugin_id: &str, key: &str, value: &str) -> Result<(), String>;
    /// 没设过返回 None。
    fn get(&self, plugin_id: &str, key: &str) -> Option<String>;
    /// 返回是否确实删过。
    fn delete(&self, plugin_id: &str, key: &str) -> bool;
}

/// 宿主注入的密钥保管后端（`PluginHost::set_secret_store`）。
pub(crate) type SharedSecretStore = RwLock<Option<Arc<dyn SecretStore>>>;

/// 读一个配置项的当前值；没写入过返回声明默认值。
pub(crate) fn read(
    storage: &SharedStorage,
    secrets: &SharedSecretStore,
    plugin_id: &str,
    item: &ConfigItem,
) -> Value {
    if let Some(store) = secret_store(secrets, item) {
        return store
            .get(plugin_id, &item.key)
            .map(Value::String)
            .unwrap_or_else(|| default_json(item));
    }
    lock(storage)
        .get(&(plugin_id.to_string(), storage_key_of(item)))
        .unwrap_or_else(|| default_json(item))
}

/// 写一个配置项（已校验的值）。
pub(crate) fn write(
    storage: &SharedStorage,
    secrets: &SharedSecretStore,
    plugin_id: &str,
    item: &ConfigItem,
    value: Value,
) -> Result<(), String> {
    if let Some(store) = secret_store(secrets, item) {
        return store
            .set(plugin_id, &item.key, value.as_str().unwrap_or_default())
            .map_err(|e| format!("密钥保管后端写入失败: {e}"));
    }
    lock(storage).set((plugin_id.to_string(), storage_key_of(item)), value);
    Ok(())
}

/// 删一个配置项的写入值，返回是否删过。
pub(crate) fn delete(
    storage: &SharedStorage,
    secrets: &SharedSecretStore,
    plugin_id: &str,
    item: &ConfigItem,
) -> bool {
    if let Some(store) = secret_store(secrets, item) {
        return store.delete(plugin_id, &item.key);
    }
    lock(storage).delete(&(plugin_id.to_string(), storage_key_of(item)))
}

/// 密钥项且宿主注入了后端时取出后端句柄；不在持锁时调宿主代码。
fn secret_store(secrets: &SharedSecretStore, item: &ConfigItem) -> Option<Arc<dyn SecretStore>> {
    item.is_secret()
        .then(|| lock_read(secrets).clone())
        .flatten()
}

/// 声明的默认值 → JSON（KV 存储与脚本侧的统一值形态）。
pub fn default_json(item: &ConfigItem) -> Value {
    match item.kind {
        ConfigType::Secret => Value::String(String::new()),
        ConfigType::Bool => Value::Bool(item.default.as_bool().unwrap_or(false)),
        ConfigType::Int => Value::from(item.default.as_integer().unwrap_or(0)),
        ConfigType::Float => Value::from(
            item.default
                .as_float()
                .or_else(|| item.default.as_integer().map(|i| i as f64))
                .unwrap_or(0.0),
        ),
        ConfigType::String | ConfigType::Enum => {
            Value::String(item.default.as_str().unwrap_or_default().to_string())
        }
    }
}

/// 校验候选值是否满足声明（类型 / 数值界 / 枚举候选）。错误信息面向
/// 脚本作者与设置界面使用者，直接可展示。
pub fn validate_value(item: &ConfigItem, value: &Value) -> Result<(), String> {
    match item.kind {
        ConfigType::Bool => {
            if !value.is_boolean() {
                return Err(format!(
                    "config {}: 需要 bool，得到 {}",
                    item.key,
                    type_name(value)
                ));
            }
        }
        ConfigType::Int => {
            let Some(d) = value.as_i64() else {
                return Err(format!(
                    "config {}: 需要整数，得到 {}",
                    item.key,
                    type_name(value)
                ));
            };
            if let Some(min) = item.min
                && (d as f64) < min
            {
                return Err(format!("config {}: {d} 小于下界 {min}", item.key));
            }
            if let Some(max) = item.max
                && (d as f64) > max
            {
                return Err(format!("config {}: {d} 超过上界 {max}", item.key));
            }
        }
        ConfigType::Float => {
            let Some(d) = value.as_f64() else {
                return Err(format!(
                    "config {}: 需要数值，得到 {}",
                    item.key,
                    type_name(value)
                ));
            };
            if let Some(min) = item.min
                && d < min
            {
                return Err(format!("config {}: {d} 小于下界 {min}", item.key));
            }
            if let Some(max) = item.max
                && d > max
            {
                return Err(format!("config {}: {d} 超过上界 {max}", item.key));
            }
        }
        ConfigType::String | ConfigType::Secret => {
            if !value.is_string() {
                return Err(format!(
                    "config {}: 需要字符串，得到 {}",
                    item.key,
                    type_name(value)
                ));
            }
        }
        ConfigType::Enum => {
            let Some(d) = value.as_str() else {
                return Err(format!(
                    "config {}: 需要枚举字符串，得到 {}",
                    item.key,
                    type_name(value)
                ));
            };
            if !item.options.iter().any(|o| o == d) {
                return Err(format!(
                    "config {}: {d:?} 不在候选 {:?} 内",
                    item.key, item.options
                ));
            }
        }
    }
    Ok(())
}

fn type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "数值",
        Value::String(_) => "字符串",
        Value::Array(_) => "数组",
        Value::Object(_) => "对象",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(kind: ConfigType, default: Value, min: Option<f64>, max: Option<f64>) -> ConfigItem {
        ConfigItem {
            key: "k".into(),
            kind,
            default: serde_json::from_value(default.clone()).unwrap(),
            label: String::new(),
            description: String::new(),
            min,
            max,
            options: vec!["a".into(), "b".into()],
        }
    }

    #[test]
    fn prefix_roundtrip() {
        assert_eq!(storage_key("columns"), "cfg.columns");
        assert!(is_config_storage_key("cfg.columns"));
        assert!(!is_config_storage_key("cat"));
        assert_eq!(config_key_of("cfg.columns"), "columns");
    }

    #[test]
    fn validate_types() {
        let i = item(ConfigType::Int, serde_json::json!(6), Some(1.0), Some(12.0));
        assert!(validate_value(&i, &serde_json::json!(6)).is_ok());
        assert!(validate_value(&i, &serde_json::json!(1)).is_ok());
        assert!(validate_value(&i, &serde_json::json!(12)).is_ok());
        assert!(validate_value(&i, &serde_json::json!(0)).is_err());
        assert!(validate_value(&i, &serde_json::json!(13)).is_err());
        assert!(validate_value(&i, &serde_json::json!(6.5)).is_err());
        assert!(validate_value(&i, &serde_json::json!("6")).is_err());

        let b = item(ConfigType::Bool, serde_json::json!(true), None, None);
        assert!(validate_value(&b, &serde_json::json!(false)).is_ok());
        assert!(validate_value(&b, &serde_json::json!(1)).is_err());

        let f = item(
            ConfigType::Float,
            serde_json::json!(0.5),
            Some(0.0),
            Some(1.0),
        );
        assert!(validate_value(&f, &serde_json::json!(0.75)).is_ok());
        assert!(validate_value(&f, &serde_json::json!(1.5)).is_err());

        let e = item(ConfigType::Enum, serde_json::json!("a"), None, None);
        assert!(validate_value(&e, &serde_json::json!("b")).is_ok());
        assert!(validate_value(&e, &serde_json::json!("c")).is_err());
        assert!(validate_value(&e, &serde_json::json!(3)).is_err());
    }

    #[test]
    fn defaults_export() {
        let f = item(ConfigType::Float, serde_json::json!(1), None, None);
        assert_eq!(default_json(&f), serde_json::json!(1.0));
        let e = item(ConfigType::Enum, serde_json::json!("a"), None, None);
        assert_eq!(default_json(&e), serde_json::json!("a"));
    }
}
