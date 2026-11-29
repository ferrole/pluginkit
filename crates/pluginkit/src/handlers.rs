//! 宿主处理器表：宿主向插件暴露具名查询/动作（`host_call(name, payload)`）。
//!
//! 与任务（后台异步）相对，handler 是**同步查询**——插件随时调用、立即
//! 返回，适合"读宿主当前状态"类需求（如库页当前选中的游戏）。实现必须
//! 快速返回：哪个线程调插件，处理器就在那个线程上内联执行，期间该插件
//! 的执行锁一直被占着。
//!
//! 权限模型与宿主函数一致：插件 manifest 未申请 handler 的 permission
//! 时，调用直接报错（gating 在调用点完成）。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use serde_json::Value;

/// handler 实现：入参（调用者插件 id, payload）进出 JSON，快速返回。
/// 内联在调用插件的线程上执行，须线程安全（宿主可跨线程共享）。
/// `plugin_id` 让宿主可按调用者隔离资源（如缓存命名空间）——handler
/// 不必信任脚本自报的身份。
pub type HostHandlerFn = Arc<dyn Fn(&str, &Value) -> Result<Value, String> + Send + Sync + 'static>;

#[derive(Default)]
pub struct HandlerTable {
    /// name → (permission, func)
    handlers: HashMap<String, (String, HostHandlerFn)>,
    /// 宿主描述文件声明的处理器名（`HostDescriptor::install`）。
    declared: Vec<String>,
}

impl HandlerTable {
    pub fn set(&mut self, name: &str, permission: &str, func: HostHandlerFn) {
        self.handlers
            .insert(name.to_string(), (permission.to_string(), func));
    }

    pub fn remove(&mut self, name: &str) {
        self.handlers.remove(name);
    }

    /// 记下宿主描述文件声明的处理器名（`HostDescriptor::install`）。
    pub fn declare(&mut self, names: impl IntoIterator<Item = String>) {
        self.declared = names.into_iter().collect();
    }

    /// 解析调用目标：处理器存在且插件权限集含它的 permission，返回函数
    /// 句柄的克隆。调用方在表锁外执行——处理器是宿主代码，不持锁跑。
    /// `plugin_id` 是调用者身份，由宿主通道注入，handler 可据此隔离资源。
    pub fn resolve(
        &self,
        name: &str,
        permissions: &std::collections::HashSet<String>,
    ) -> Result<HostHandlerFn, String> {
        let (permission, func) = self
            .handlers
            .get(name)
            .ok_or_else(|| {
                if self.declared.is_empty() {
                    format!("宿主处理器 {name:?} 不存在")
                } else {
                    format!(
                        "宿主处理器 {name:?} 不存在（宿主声明的处理器: {}）",
                        self.declared.join(", ")
                    )
                }
            })?;
        if !permissions.contains(permission) {
            return Err(format!(
                "缺少权限 {permission:?}（manifest 未申请，无法调用 {name:?}）"
            ));
        }
        Ok(Arc::clone(func))
    }

    /// 调用（权限校验由调用方传入插件权限集完成）。
    pub fn call(
        &self,
        name: &str,
        plugin_id: &str,
        permissions: &std::collections::HashSet<String>,
        payload: &Value,
    ) -> Result<Value, String> {
        self.resolve(name, permissions)?(plugin_id, payload)
    }

    pub fn is_empty(&self) -> bool {
        self.handlers.is_empty()
    }
}

/// 跨线程共享表（插件引擎闭包与 PluginHost 共用）。
pub type SharedHandlerTable = Arc<RwLock<HandlerTable>>;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn call_with_permission_gate() {
        let mut t = HandlerTable::default();
        t.set(
            "echo",
            "library",
            Arc::new(|pid: &str, p: &Value| Ok(json!({ "got": p["x"], "caller": pid }))),
        );
        let perms_full: std::collections::HashSet<_> = ["library".to_string()].into();
        let perms_none: std::collections::HashSet<_> = [].into();

        let ok = t
            .call("echo", "demo", &perms_full, &json!({ "x": 7 }))
            .unwrap();
        assert_eq!(ok["got"], 7);
        assert_eq!(ok["caller"], "demo");
        let err = t.call("echo", "demo", &perms_none, &json!({})).unwrap_err();
        assert!(err.contains("缺少权限"));
        let err = t.call("nope", "demo", &perms_full, &json!({})).unwrap_err();
        assert!(err.contains("不存在"));
    }
}
