//! 插件 tray 桥（roadmap §4.6，feature = "tray" 门控）。
//!
//! 把 examples/plugin_demo.rs 里手写的 tray-icon 拼装段收进 crate：从
//! `PluginHost::menus(true)` 拉条目拼系统托盘菜单，点击经 channel 缓冲、
//! 由宿主在轮询循环里 [`TrayBridge::take_clicks`] 取走。对外一收到底：
//! 构建 [`TrayBridge::new`] + 插件装卸后重建菜单 [`TrayBridge::sync_tray`]。
//!
//! 为什么 feature 门控：tray-icon/muda 依赖较重且 anyemu 未接托盘；宿主
//! opt-in（`--features tray`），不用的宿主零依赖成本。
//!
//! macOS 注意：托盘必须在主线程构建（gpui 主线程运行期没问题），且
//! `MenuEvent::set_event_handler` 是**进程级全局**——多次调用会替换前一个
//! handler；本桥只在真正建图标时设一次 handler，`sync_tray` 只热替换菜单
//! 不重设 handler，就是为了绕开这个坑。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use pluginkit::PluginHost;

use crate::menu::{PluginMenuAction, tray_items};

/// 菜单条目 id 前缀（tray 命名空间：与原生菜单 id 空间隔离，事件路由
/// 按 id 反查路由表）。
const TRAY_ID_PREFIX: &str = "tray:";

/// 菜单条目 id：`tray:{plugin_id}:{fn_name}`（旧 demo 同款——插件同
/// path 改函数名后，旧点击按新路由表反查不到，静默丢弃即可）。
fn tray_entry_id(action: &PluginMenuAction) -> String {
    format!("{TRAY_ID_PREFIX}{}:{}", action.plugin_id, action.fn_name)
}

/// 菜单标题：path 叶段（`分组/子组/条目` 的最后一段）。
fn tray_entry_title(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// 插件 tray 桥：图标存活句柄 + 条目路由表 + 点击事件队列，宿主持一份。
pub struct TrayBridge {
    /// None = 无条目或托盘构建失败（不阻塞应用，宿主按空托盘处理）。
    icon: Option<tray_icon::TrayIcon>,
    /// rebuild_menu 的产物槽：new 喂 TrayIconBuilder，sync_tray 喂
    /// set_menu 热替换。取走即空。
    pending_menu: Option<tray_icon::menu::Menu>,
    targets: Arc<Mutex<HashMap<String, PluginMenuAction>>>,
    rx: Option<Arc<Mutex<std::sync::mpsc::Receiver<String>>>>,
}

impl TrayBridge {
    /// 构建托盘：拉 `host.menus(true)` 拼菜单。无条目 → 不建图标、不设
    /// 事件 handler（返回空桥，`take_clicks` 恒空）；托盘构建失败仅 log，
    /// 不阻塞应用。
    pub fn new(host: &PluginHost) -> Self {
        let targets: Arc<Mutex<HashMap<String, PluginMenuAction>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let mut bridge = Self {
            icon: None,
            pending_menu: None,
            targets,
            rx: None,
        };
        let items = tray_items(host);
        if items.is_empty() {
            return bridge;
        }
        bridge.rebuild_menu_from(&items);
        let Some(menu) = bridge.pending_menu.take() else {
            return bridge;
        };
        // MenuEvent handler 进程级唯一：只在建图标时设一次（sync_tray 不动它）
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        tray_icon::menu::MenuEvent::set_event_handler(Some(Arc::new(
            move |e: tray_icon::menu::MenuEvent| {
                let _ = tx.send(e.id().as_ref().to_string());
            },
        )));
        bridge.rx = Some(Arc::new(Mutex::new(rx)));
        match tray_icon::TrayIconBuilder::new()
            .with_menu(Box::new(menu))
            .with_tooltip("pluginkit")
            .build()
        {
            Ok(icon) => bridge.icon = Some(icon),
            Err(e) => {
                // 托盘失败不该阻塞应用：菜单功能全在窗口内仍可用
                tracing::warn!(error = ?e, "tray 构建失败（忽略）");
            }
        }
        bridge
    }

    /// 插件装卸/热重载后重建托盘菜单（不重建图标——换图标有闪烁成本，
    /// muda 支持运行期热替换菜单）。条目为空时清空菜单。
    pub fn sync_tray(&mut self, host: &PluginHost) {
        let items = tray_items(host);
        let menu = if items.is_empty() {
            self.targets.lock().unwrap().clear();
            None
        } else {
            self.rebuild_menu_from(&items);
            self.pending_menu.take()
        };
        // 图标不存在（首建失败/本就无条目）时只同步路由表，无图标可换
        if let Some(icon) = &self.icon {
            icon.set_menu(menu.map(|m| Box::new(m) as Box<dyn tray_icon::menu::ContextMenu>));
        } else {
            // 无图标时丢弃拼好的菜单（宿主后续拿到图标也没有事件来源）
            self.pending_menu = None;
        }
    }

    /// 取走自上次调用以来被点击的条目（按路由表反查成 action；点击可能
    /// 早于条目重建——路由表已变的点击静默丢弃，与旧 demo 行为一致）。
    pub fn take_clicks(&self) -> Vec<PluginMenuAction> {
        let Some(rx) = &self.rx else {
            return Vec::new();
        };
        let mut hits = Vec::new();
        let rx = rx.lock().unwrap();
        let targets = self.targets.lock().unwrap();
        while let Ok(id) = rx.try_recv() {
            if let Some(a) = targets.get(&id) {
                hits.push(a.clone());
            }
        }
        hits
    }

    /// 从条目列表拼菜单（存 pending_menu）+ 重建路由表。纯拼装不含系统
    /// 调用，可测部分（id/标题映射）已拆为顶层纯函数。
    fn rebuild_menu_from(&mut self, items: &[(String, PluginMenuAction)]) {
        let menu = tray_icon::menu::Menu::new();
        let mut targets = self.targets.lock().unwrap();
        targets.clear();
        for (path, action) in items {
            let id = tray_entry_id(action);
            let item =
                tray_icon::menu::MenuItem::with_id(id.clone(), tray_entry_title(path), true, None);
            if menu.append(&item).is_err() {
                continue;
            }
            targets.insert(id, action.clone());
        }
        self.pending_menu = Some(menu);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 拼装映射纯函数：id 携 plugin:fn（路由表键）、标题取 path 叶段。
    /// 真托盘构建（TrayIconBuilder）要主线程 NSStatusItem，单测不碰；
    /// rebuild_menu 的循环体就这两条映射 + append + 入表，映射钉住即可。
    #[test]
    fn tray_entry_mapping() {
        let a = PluginMenuAction {
            plugin_id: "demo".into(),
            fn_name: "do_reset".into(),
        };
        assert_eq!(tray_entry_id(&a), "tray:demo:do_reset");
        assert_eq!(tray_entry_title("插件注入/计数器/清零"), "清零");
        // 无分隔符的裸 path 原样作标题（宽容：注册表不强制分层）
        assert_eq!(tray_entry_title("退出"), "退出");
    }
}
