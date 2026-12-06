//! # pluginkit-gpui —— pluginkit 的 gpui 绑定层
//!
//! 职责：把插件脚本产出的 UI 描述树（[`tree::UiNode`]）渲染成 gpui 元素，
//! 并把交互事件经 `register_hook("ui_event", …)` 约定回投给插件。
//! 插件脚本永不触碰 gpui 句柄，沙箱边界 = 描述树能表达的一切。

pub mod bridge;
pub mod dock;
pub mod logs;
pub mod menu;
pub mod portal;
pub mod render;
pub mod surface;
pub mod tabs;
pub mod theme;
#[cfg(feature = "tray")]
pub mod tray;
pub mod tree;

pub use bridge::{ModalCloser, ModalOpener, PanelError, UiBridge};
pub use dock::{DockAction, DockZone, PanelDockState, render_docked};
pub use logs::{LOGS_TAB_ID, LogsView};
pub use menu::{PluginMenuAction, build_menu_tree, menu_items, tray_items};
pub use portal::{HostPanel, PluginPanels, palette as portal_palette};
pub use render::{
    HostView, NavActivate, NavItem, NodeCtx, NodeEmit, NodeRenderer, Sink, UiEventTarget,
};
pub use surface::Surface;
pub use tabs::ExtensionTabs;
pub use theme::Theme;
#[cfg(feature = "tray")]
pub use tray::TrayBridge;
pub use tree::{ButtonKind, TreeError, UiEvent, UiEventKind, UiNode, UiSpacing, parse_tree};
