//! 插件配置值层：schema 值校验 + 存储键前缀 + 默认值导出。
//!
//! 清单（`[[config]]`）声明 schema，见 [`crate::manifest::ConfigItem`]；
//! 本模块管运行期的值：脚本 `config_set` 与宿主设置界面的写入都经
//! [`validate_value`] 过一遍，持久化落在插件私有 KV 存储的保留前缀
//! `cfg.` 下——与 storage_* 共用同一后端（配额/持久化/检查器全复用），
//! 但键名空间隔离，`storage_keys` 看不到也不该看到配置键。

use serde_json::Value;

use crate::manifest::{ConfigItem, ConfigType};

/// KV 存储里配置键的保留前缀。
pub const CONFIG_KEY_PREFIX: &str = "cfg.";

/// 配置键 → KV 存储键。
pub fn storage_key(key: &str) -> String {
    format!("{CONFIG_KEY_PREFIX}{key}")
}

/// KV 存储键是否是配置键（storage_keys / 存储检查器过滤展示用）。
pub fn is_config_storage_key(storage_key: &str) -> bool {
    storage_key.starts_with(CONFIG_KEY_PREFIX)
}

/// 从 KV 存储键还原配置键（`cfg.columns` → `columns`）。
pub fn config_key_of(storage_key: &str) -> &str {
    storage_key
        .strip_prefix(CONFIG_KEY_PREFIX)
        .unwrap_or(storage_key)
}

/// 声明的默认值 → JSON（KV 存储与脚本侧的统一值形态）。
pub fn default_json(item: &ConfigItem) -> Value {
    match item.kind {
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
        ConfigType::String => {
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
