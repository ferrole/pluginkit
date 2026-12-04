//! `type = "secret"` 的配置项：不能有默认值；值只经宿主注入的保管后端
//! 进出，没注入时落在插件 KV 存储的 `sec.` 前缀下。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use pluginkit::config::{self, SecretStore};
use pluginkit::{BreakerConfig, PluginHost, PluginManifest, SandboxPolicy};

const MANIFEST: &str = r#"id "p"
name "p"
permissions "config" "storage"
config {
    key "api_key"
    type "secret"
    label "API 密钥"
}
config {
    key "columns"
    type "int"
    default 6
}
"#;

const SCRIPT: &str = r#"
fn get_key() { config_get("api_key"); }
fn set_key(v) { config_set("api_key", v); }
fn wrong_type() { config_set("api_key", 42); }
fn all() { config_all(); }
fn reset() { config_reset(); }
fn raw_storage_key() { storage_get("sec.api_key"); }
"#;

#[derive(Default)]
struct MemorySecretStore(Mutex<HashMap<(String, String), String>>);
impl SecretStore for MemorySecretStore {
    fn set(&self, plugin_id: &str, key: &str, value: &str) -> Result<(), String> {
        self.0
            .lock()
            .unwrap()
            .insert((plugin_id.to_string(), key.to_string()), value.to_string());
        Ok(())
    }
    fn get(&self, plugin_id: &str, key: &str) -> Option<String> {
        self.0
            .lock()
            .unwrap()
            .get(&(plugin_id.to_string(), key.to_string()))
            .cloned()
    }
    fn delete(&self, plugin_id: &str, key: &str) -> bool {
        self.0
            .lock()
            .unwrap()
            .remove(&(plugin_id.to_string(), key.to_string()))
            .is_some()
    }
}

fn call(
    h: &PluginHost,
    f: &str,
    args: &[serde_json::Value],
) -> Result<serde_json::Value, pluginkit::PluginError> {
    h.call_plugin_fn("p", f, args)
}

fn kv_of(h: &PluginHost) -> Vec<(String, serde_json::Value)> {
    h.plugin_storage("p")
}

#[test]
fn manifest_rules_for_secrets() {
    let m = PluginManifest::parse_kdl(MANIFEST).unwrap();
    assert!(m.config[0].is_secret());
    assert!(!m.config[1].is_secret());
    assert_eq!(config::default_json(&m.config[0]), serde_json::json!(""));

    let err = |src: &str| PluginManifest::parse_kdl(src).unwrap_err().to_string();
    // 密钥不能有默认值：清单随插件分发
    assert!(
        err("id \"a\"\nname \"x\"\npermissions \"config\"\nconfig {\n    key \"k\"\n    type \"secret\"\n    default \"hunter2\"\n}\n")
            .contains("type=secret 不能有默认值")
    );
    // TOML 的 default 是必填字段：密钥写空串
    let toml = PluginManifest::parse(
        "id = \"a\"\nname = \"x\"\npermissions = [\"config\"]\n[[config]]\nkey = \"k\"\ntype = \"secret\"\ndefault = \"\"\n",
    )
    .unwrap();
    assert!(toml.config[0].is_secret());
    assert!(PluginManifest::parse(
        "id = \"a\"\nname = \"x\"\npermissions = [\"config\"]\n[[config]]\nkey = \"k\"\ntype = \"secret\"\ndefault = \"x\"\n"
    )
    .is_err());
    // 其它类型照旧必须写 default
    assert!(err("id \"a\"\nname \"x\"\npermissions \"config\"\nconfig {\n    key \"k\"\n    type \"int\"\n}\n").contains("缺 default"));
}

#[test]
fn without_a_store_secrets_live_in_the_plugin_kv_under_their_own_prefix() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source_kdl(MANIFEST, SCRIPT).unwrap();
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!(""));
    call(&h, "set_key", &[serde_json::json!("abc")]).unwrap();
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!("abc"));
    // 没注入后端：明文落在插件 KV 的 sec. 前缀下，和普通配置的 cfg. 分开
    let kv = kv_of(&h);
    assert_eq!(kv, [("sec.api_key".to_string(), serde_json::json!("abc"))]);
    assert!(config::is_secret_storage_key("sec.api_key"));
    assert!(!config::is_secret_storage_key("cfg.columns"));
    assert!(config::is_config_storage_key("sec.api_key"));
    assert_eq!(config::config_key_of("sec.api_key"), "api_key");
    // 宿主侧读写同一条路
    assert_eq!(
        h.config_value_of("p", "api_key"),
        Some(serde_json::json!("abc"))
    );
    h.config_set_value("p", "api_key", serde_json::json!("xyz"))
        .unwrap();
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!("xyz"));

    // 类型校验：密钥是字符串
    assert!(
        call(&h, "wrong_type", &[])
            .unwrap_err()
            .to_string()
            .contains("需要字符串")
    );
    assert_eq!(
        call(&h, "all", &[]).unwrap(),
        serde_json::json!({ "api_key": "xyz", "columns": 6 })
    );
    assert_eq!(call(&h, "reset", &[]).unwrap(), serde_json::json!(1));
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!(""));
}

#[test]
fn with_a_store_secrets_never_touch_the_plugin_kv() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    let store = Arc::new(MemorySecretStore::default());
    h.set_secret_store(Arc::clone(&store) as Arc<dyn SecretStore>)
        .unwrap();
    h.load_source_kdl(MANIFEST, SCRIPT).unwrap();
    call(&h, "set_key", &[serde_json::json!("abc")]).unwrap();
    assert_eq!(store.get("p", "api_key").as_deref(), Some("abc"));
    // 脚本从 storage 这条路看不到密钥
    assert_eq!(
        call(&h, "raw_storage_key", &[]).unwrap(),
        serde_json::json!(null)
    );
    assert!(kv_of(&h).is_empty());
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!("abc"));
    // 宿主设置界面写进后端
    h.config_set_value("p", "api_key", serde_json::json!("xyz"))
        .unwrap();
    assert_eq!(store.get("p", "api_key").as_deref(), Some("xyz"));
    assert_eq!(call(&h, "reset", &[]).unwrap(), serde_json::json!(1));
    assert_eq!(store.get("p", "api_key"), None);
    assert_eq!(
        h.config_value_of("p", "api_key"),
        Some(serde_json::json!(""))
    );
}

/// 一个会拒绝写入的后端：错误原样回到调用方，旧值不动。
struct Refusing;
impl SecretStore for Refusing {
    fn set(&self, _: &str, key: &str, _: &str) -> Result<(), String> {
        Err(format!("钥匙串锁住了（{key}）"))
    }
    fn get(&self, _: &str, _: &str) -> Option<String> {
        Some("old".into())
    }
    fn delete(&self, _: &str, _: &str) -> bool {
        false
    }
}

#[test]
fn store_errors_reach_the_caller_and_old_values_survive() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.set_secret_store(Arc::new(Refusing) as Arc<dyn SecretStore>)
        .unwrap();
    h.load_source_kdl(MANIFEST, SCRIPT).unwrap();
    let err = call(&h, "set_key", &[serde_json::json!("abc")])
        .unwrap_err()
        .to_string();
    assert!(err.contains("钥匙串锁住了（api_key）"), "{err}");
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!("old"));
    let err = h
        .config_set_value("p", "api_key", serde_json::json!("abc"))
        .unwrap_err();
    assert!(err.contains("钥匙串锁住了"), "{err}");
}

#[test]
fn installing_a_store_moves_secrets_already_in_the_kv() {
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source_kdl(MANIFEST, SCRIPT).unwrap();
    call(&h, "set_key", &[serde_json::json!("abc")]).unwrap();
    let store = Arc::new(MemorySecretStore::default());
    h.set_secret_store(Arc::clone(&store) as Arc<dyn SecretStore>)
        .unwrap();
    // 搬过去了，KV 里的明文删掉；对已加载的插件立即生效，不用重建引擎
    assert_eq!(store.get("p", "api_key").as_deref(), Some("abc"));
    assert!(kv_of(&h).is_empty());
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!("abc"));

    // 搬不动：错误里说清是哪一个，KV 里的原样留着；后端已经换上，之后
    // 的读写走它
    let h = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    h.load_source_kdl(MANIFEST, SCRIPT).unwrap();
    call(&h, "set_key", &[serde_json::json!("abc")]).unwrap();
    let err = h.set_secret_store(Arc::new(Refusing)).unwrap_err();
    assert!(err.contains("sec.api_key"), "{err}");
    assert_eq!(kv_of(&h).len(), 1, "KV 里的密钥没被删");
    assert_eq!(call(&h, "get_key", &[]).unwrap(), serde_json::json!("old"));
}

#[test]
fn storage_key_helpers_follow_the_item_type() {
    let secret = &PluginManifest::parse_kdl(MANIFEST).unwrap().config[0];
    let plain = &PluginManifest::parse_kdl(MANIFEST).unwrap().config[1];
    assert_eq!(config::storage_key("k"), "cfg.k");
    assert_eq!(config::storage_key_of(secret), "sec.api_key");
    assert_eq!(config::storage_key_of(plain), "cfg.columns");
    assert_eq!(config::secret_storage_key("k"), "sec.k");
}
