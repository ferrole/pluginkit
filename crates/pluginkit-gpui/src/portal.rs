//! 插件界面放进 portal（anycms-gpui 的可自由划分的区域）：插件用
//! `register_panel` 登记的面板各成一页，页签换组、分割、拖动、浮出窗口、
//! 排布存取都是 portal 的。
//!
//! ```no_run
//! use gpui_kit::{AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _, Window, div};
//! use pluginkit_gpui::UiBridge;
//! use pluginkit_gpui::portal::{self, HostPanel, PluginPanels};
//! use pluginkit_gpui::render::UiEventTarget;
//! use pluginkit_gpui::HostView;
//!
//! struct Workbench {
//!     bridge: UiBridge,
//!     center: Entity<HostPanel<Workbench>>,
//!     portal: Option<portal::Portal>,
//!     panels: PluginPanels<Workbench>,
//! }
//!
//! impl UiEventTarget for Workbench {
//!     fn on_ui_event(&mut self, ev: pluginkit_gpui::UiEvent, cx: &mut Context<Self>) {
//!         self.bridge.dispatch_standard(ev, cx);
//!     }
//! }
//!
//! impl HostView for Workbench {
//!     fn bridge(&self) -> &UiBridge {
//!         &self.bridge
//!     }
//!     fn bridge_mut(&mut self) -> &mut UiBridge {
//!         &mut self.bridge
//!     }
//! }
//!
//! impl Render for Workbench {
//!     fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
//!         let portal = self.portal.get_or_insert_with(|| {
//!             let palette = portal::palette(&self.bridge.theme());
//!             let portal = portal::Portal::new("workbench", palette, window, cx);
//!             portal.set_center(portal::PortalLayout::single(self.center.clone()), window, cx);
//!             self.panels.register(&portal, cx);
//!             portal
//!         });
//!         // 每帧对账：新登记的面板放进来，撤掉的拿掉
//!         self.panels.sync(&self.bridge, portal, window, cx);
//!         div().size_full().child(portal.view())
//!     }
//! }
//! ```
//!
//! 要点：
//!
//! - 面板在自己的更新里借宿主视图渲染（[`HostView`]）：插件函数、控件实体、
//!   事件回投都和宿主自己渲染时一样，宿主的 `on_ui_event` 照常收到事件；
//!   宿主视图重绘时面板跟着重绘。
//! - 面板跟着登记走，不能在页签上关掉；想让它消失，停用插件。
//! - 排布存盘后，插件不在了的页签下次载入时由对账拿掉，不会留下空页。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use anycms_gpui::portal::{PanelInfo, PanelState, PortalTarget};
use anycms_gpui::{Palette, PortalPanel};
use gpui_kit::base::dock::{Panel, PanelEvent};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, Render, SharedString, WeakEntity, Window, div, px, rgb,
};
use pluginkit::PanelEntry;

use crate::bridge::UiBridge;
use crate::dock::DockZone;
use crate::render::{HostView, NavItem};
use crate::theme::Theme;

pub use anycms_gpui::portal::{
    DockAreaState, DockPlacement, Portal, PortalDock, PortalGroup, PortalLayout, PortalOptions,
    PortalPanelView,
};

type Nav = Rc<RefCell<Vec<NavItem>>>;

/// 插件主题换成 portal 的调色板。portal 的页签行、内容框和停靠区读这份
/// 颜色；Theme 里没有的语义色用相近的 token 顶上：底色都是面板色，页签
/// 行和悬停底是分隔线的颜色，成功色用强调色。
pub fn palette(theme: &Theme) -> Palette {
    let panel = rgb(theme.panel);
    let hairline = rgb(theme.hairline);
    let text = rgb(theme.text);
    let muted = rgb(theme.text_muted);
    let accent = rgb(theme.accent);
    let danger = rgb(theme.danger);
    let lum = |c: u32| {
        let [r, g, b] = [(c >> 16) & 255, (c >> 8) & 255, c & 255].map(|v| v as f32 / 255.0);
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    Palette {
        dark: lum(theme.text) > 0.5,
        app_bg: panel,
        sidebar_bg: panel,
        panel_bg: panel,
        row_bg: hairline,
        field_bg: hairline,
        border: hairline,
        border_strong: hairline,
        text_primary: text,
        text_muted: muted,
        text_faint: muted,
        accent_bg: accent,
        accent_hover_bg: accent,
        accent_text: Palette::on_color(accent),
        button_bg: panel,
        button_hover_bg: hairline,
        button_active_bg: hairline,
        ok: accent,
        warn: rgb(theme.warn),
        danger,
        ok_fill: accent,
        danger_fill: danger,
        stage_bg: panel,
        scrim_bg: gpui_kit::rgba(0x0000008C),
        toast_bg: panel,
        hud_bg: panel,
        hud_text: text,
        log_bg: panel,
        r_sm: px(theme.radius_sm),
        r_md: px(theme.radius_md),
        r_lg: px(theme.radius),
        gap_sm: px(theme.gap),
        gap_md: px(theme.gap_lg),
        gap_lg: px(theme.gap_lg),
        page_pad: px(theme.padding),
    }
}

/// 页签标题：插件名；一个插件登记了多块面板时带上面板 id。
fn title_of(bridge: &UiBridge, entry: &PanelEntry) -> SharedString {
    let name = bridge
        .host
        .manifest_of(&entry.plugin_id)
        .map(|m| m.name.clone())
        .unwrap_or_else(|| entry.plugin_id.clone());
    let shared = bridge
        .host
        .panels()
        .iter()
        .filter(|p| p.plugin_id == entry.plugin_id)
        .count()
        > 1;
    if shared {
        format!("{name} · {}", entry.id).into()
    } else {
        name.into()
    }
}

/// 一块面板的排布键：插件 id 和面板 id 之间隔一个 NUL，两段里带 `/` 也不会串。
fn key_of(plugin_id: &str, panel_id: &str) -> String {
    format!("{plugin_id}\0{panel_id}")
}

/// 一块插件面板，portal 里的一页。
///
/// 不直接构造：交给 [`PluginPanels`] 对账，或者由它登记的构造函数从存盘的
/// 排布里重建。
pub struct PluginPanel<H: HostView> {
    name: &'static str,
    entry: PanelEntry,
    host: WeakEntity<H>,
    portal: Option<Portal>,
    nav: Nav,
    title: SharedString,
    focus: FocusHandle,
}

impl<H: HostView> PluginPanel<H> {
    pub fn new(
        name: &'static str,
        entry: PanelEntry,
        host: &Entity<H>,
        portal: Option<Portal>,
        cx: &mut Context<Self>,
    ) -> Self {
        // 宿主视图重绘（事件泵派发完、宿主自己改了状态）时面板跟着重绘
        cx.observe(host, |_, _, cx| cx.notify()).detach();
        Self {
            name,
            title: entry.plugin_id.clone().into(),
            entry,
            host: host.downgrade(),
            portal,
            nav: Rc::new(RefCell::new(Vec::new())),
            focus: cx.focus_handle(),
        }
    }

    pub fn entry(&self) -> &PanelEntry {
        &self.entry
    }

    /// 排布键，同 [`UiBridge::set_surface_nav`] 的界面名。
    pub fn key(&self) -> String {
        key_of(&self.entry.plugin_id, &self.entry.id)
    }

    /// 对账时把登记和页签标题写进来。标题不在这里读宿主视图：对账跑在
    /// 宿主视图自己的更新里，那时读不了它。
    fn sync(
        &mut self,
        entry: PanelEntry,
        title: SharedString,
        portal: Portal,
        cx: &mut Context<Self>,
    ) {
        self.portal = Some(portal);
        self.title = title;
        if self.entry.plugin_id != entry.plugin_id || self.entry.render_fn != entry.render_fn {
            self.entry = entry;
            cx.notify();
        } else {
            self.entry = entry;
        }
    }

    /// 摘导航条目要改桥，而面板被告知不显示时宿主视图可能正被租用（对账
    /// 把面板移出排布就跑在宿主的更新里），挪到这一轮更新之后。
    fn hide_nav(&self, cx: &mut App) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let key = self.key();
        cx.defer(move |cx| {
            host.update(cx, |host, _| host.bridge_mut().hide_surface(&key));
        });
    }

    /// 面板现在在哪条区域（导航条目的分区）。
    fn zone(this: &Entity<Self>, portal: Option<&Portal>, cx: &App) -> &'static str {
        let placement = portal.and_then(|portal| portal.region_of(Portal::panel_id(this), cx));
        match placement {
            Some(DockPlacement::Left) => "left",
            Some(DockPlacement::Right) => "right",
            Some(DockPlacement::Bottom) => "bottom",
            _ => "center",
        }
    }
}

impl<H: HostView> Panel for PluginPanel<H> {
    fn panel_name(&self) -> &'static str {
        self.name
    }

    /// 面板跟着登记走：对账每帧都做，关掉了会立刻放回来，所以不给关。
    fn closable(&self, _cx: &App) -> bool {
        false
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        if !active {
            self.hide_nav(cx);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.hide_nav(cx);
    }

    /// 哪块插件面板：对账靠它把重建出来的页签认回去。
    fn dump(&self, _cx: &App) -> PanelState {
        PanelState {
            panel_name: self.name.to_string(),
            children: Vec::new(),
            info: PanelInfo::panel(serde_json::json!({
                "plugin": self.entry.plugin_id,
                "panel": self.entry.id,
            })),
        }
    }
}

impl<H: HostView> EventEmitter<PanelEvent> for PluginPanel<H> {}

impl<H: HostView> Focusable for PluginPanel<H> {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl<H: HostView> Render for PluginPanel<H> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(host) = self.host.upgrade() else {
            return div().into_any_element();
        };
        let zone = Self::zone(&cx.entity(), self.portal.as_ref(), cx);
        let key = self.key();
        let entry = self.entry.clone();
        let (content, title) = host.update(cx, |host, cx| {
            let title = title_of(host.bridge(), &entry);
            let content = host.bridge_mut().render_surface(
                &key,
                Rc::clone(&self.nav),
                window,
                cx,
                |bridge, window, cx| bridge.render_panel(&entry, zone, window, cx),
            );
            (content, title)
        });
        self.title = title;
        content
    }
}

impl<H: HostView> PortalPanel for PluginPanel<H> {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.title.clone()
    }

    fn floating_window(&self) -> anycms_gpui::FloatingWindow {
        anycms_gpui::FloatingWindow {
            title: self.title.clone(),
            size: (480.0, 320.0),
            min_size: (280.0, 180.0),
            narrowest: 280.0,
        }
    }
}

/// 宿主自己的内容放进 portal 的一页。和插件面板同一个办法：渲染时借宿主
/// 视图，`draw` 里拿得到宿主的桥，可以放扩展点、日志这类要回投事件的
/// 内容。
pub struct HostPanel<H: HostView> {
    name: &'static str,
    title: SharedString,
    surface: String,
    draw: Rc<Draw<H>>,
    host: WeakEntity<H>,
    nav: Nav,
    focus: FocusHandle,
}

type Draw<H> = dyn Fn(&mut UiBridge, &mut Window, &mut Context<H>) -> AnyElement;

impl<H: HostView> HostPanel<H> {
    pub fn new(
        name: &'static str,
        title: impl Into<SharedString>,
        host: &Entity<H>,
        draw: impl Fn(&mut UiBridge, &mut Window, &mut Context<H>) -> AnyElement + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.observe(host, |_, _, cx| cx.notify()).detach();
        Self {
            name,
            title: title.into(),
            surface: key_of("host", name),
            draw: Rc::new(draw),
            host: host.downgrade(),
            nav: Rc::new(RefCell::new(Vec::new())),
            focus: cx.focus_handle(),
        }
    }

    /// 让 `portal.load` 认得这块内容：载入时照原样再建一块，状态在宿主
    /// 那边，不受影响。宿主在 `load` 之前调一次，`draw` 和建这块内容时给的一样。
    pub fn register(
        name: &'static str,
        title: impl Into<SharedString>,
        host: &Entity<H>,
        draw: impl Fn(&mut UiBridge, &mut Window, &mut Context<H>) -> AnyElement + 'static,
        portal: &Portal,
        cx: &mut App,
    ) {
        let title: SharedString = title.into();
        let draw: Rc<Draw<H>> = Rc::new(draw);
        let host = host.downgrade();
        portal.register_panel(cx, name, move |state, _window, cx| {
            let saved = match &state.info {
                PanelInfo::Panel(info) => info["title"].as_str().map(str::to_owned),
                _ => None,
            };
            let title: SharedString = saved.unwrap_or_else(|| title.as_ref().to_owned()).into();
            let view = cx.new(|cx| HostPanel {
                name,
                title,
                surface: key_of("host", name),
                draw: Rc::clone(&draw),
                host: host.clone(),
                nav: Rc::new(RefCell::new(Vec::new())),
                focus: cx.focus_handle(),
            });
            // 载入是宿主自己调的，这时它还在
            if let Some(host) = host.upgrade() {
                view.update(cx, |_, cx| {
                    cx.observe(&host, |_, _, cx| cx.notify()).detach()
                });
            }
            view
        });
    }

    /// 摘导航条目要改桥，而被告知不显示时宿主视图可能正被租用，挪到这一轮
    /// 更新之后（同 [`PluginPanel`]）。
    fn hide_nav(&self, cx: &mut App) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let surface = self.surface.clone();
        cx.defer(move |cx| {
            host.update(cx, |host, _| host.bridge_mut().hide_surface(&surface));
        });
    }
}

impl<H: HostView> Panel for HostPanel<H> {
    fn panel_name(&self) -> &'static str {
        self.name
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        if !active {
            self.hide_nav(cx);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.hide_nav(cx);
    }

    fn dump(&self, _cx: &App) -> PanelState {
        PanelState {
            panel_name: self.name.to_string(),
            children: Vec::new(),
            info: PanelInfo::panel(serde_json::json!({ "title": self.title })),
        }
    }
}

impl<H: HostView> EventEmitter<PanelEvent> for HostPanel<H> {}

impl<H: HostView> Focusable for HostPanel<H> {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl<H: HostView> Render for HostPanel<H> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(host) = self.host.upgrade() else {
            return div().into_any_element();
        };
        let surface = self.surface.clone();
        let draw = Rc::clone(&self.draw);
        host.update(cx, |host, cx| {
            host.bridge_mut().render_surface(
                &surface,
                Rc::clone(&self.nav),
                window,
                cx,
                |bridge, window, cx| draw(bridge, window, cx),
            )
        })
    }
}

impl<H: HostView> PortalPanel for HostPanel<H> {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.title.clone()
    }
}

/// 把登记着的插件面板对进 portal：新登记的建视图放进去，撤掉的拿掉。
/// 宿主每帧渲染时调一次 [`Self::sync`]。
pub struct PluginPanels<H: HostView> {
    host: WeakEntity<H>,
    /// 存盘的排布里认面板用的名字，一个应用里各建一套时别重名。
    name: &'static str,
    /// 排布键 → 视图。面板离开排布之后视图留着：存盘的排布靠它重建。
    views: Rc<RefCell<HashMap<String, Entity<PluginPanel<H>>>>>,
}

impl<H: HostView> PluginPanels<H> {
    pub fn new(name: &'static str, host: &Entity<H>) -> Self {
        Self {
            host: host.downgrade(),
            name,
            views: Rc::new(RefCell::new(HashMap::new())),
        }
    }

    /// 让 `portal.load` 认得插件面板：宿主在 `load` 之前调一次。
    pub fn register(&self, portal: &Portal, cx: &mut App) {
        let views = Rc::clone(&self.views);
        let host = self.host.clone();
        let name = self.name;
        portal.register_panel(cx, self.name, move |state, _window, cx| {
            let (plugin_id, id) = identity(state).unwrap_or_default();
            let key = key_of(&plugin_id, &id);
            let mut views = views.borrow_mut();
            views.get(&key).cloned().unwrap_or_else(|| {
                // 插件已经不在了：建一块查不到登记的空面板，下一帧对账会拿掉它
                let entry = PanelEntry {
                    plugin_id: plugin_id.clone(),
                    id,
                    render_fn: String::new(),
                    default_zone: "right".into(),
                };
                let view = cx.new(|cx| {
                    PluginPanel::new(
                        name,
                        entry,
                        &host.upgrade().expect("宿主视图还在"),
                        None,
                        cx,
                    )
                });
                views.insert(key, view.clone());
                view
            })
        });
    }

    /// 一块面板的视图：想把它选到前面、浮出去或者挪个地方时用。
    pub fn get(&self, plugin_id: &str, panel_id: &str) -> Option<Entity<PluginPanel<H>>> {
        self.views
            .borrow()
            .get(&key_of(plugin_id, panel_id))
            .cloned()
    }

    pub fn sync(&mut self, bridge: &UiBridge, portal: &Portal, window: &mut Window, cx: &mut App) {
        let Some(host) = self.host.upgrade() else {
            return;
        };
        let panels = bridge.panels();
        let mut views = self.views.borrow_mut();

        for entry in &panels {
            let key = key_of(&entry.plugin_id, &entry.id);
            views.entry(key).or_insert_with(|| {
                cx.new(|cx| PluginPanel::new(self.name, entry.clone(), &host, None, cx))
            });
        }
        let gone = views
            .iter()
            .filter(|(key, _)| !panels.iter().any(|p| &key_of(&p.plugin_id, &p.id) == *key))
            .map(|(key, view)| (key.clone(), view.clone()))
            .collect::<Vec<_>>();
        for (key, view) in gone {
            views.remove(&key);
            portal.remove_panel(view.clone(), window, cx);
        }

        for entry in panels {
            let key = key_of(&entry.plugin_id, &entry.id);
            let view = &views[&key];
            let title = title_of(bridge, &entry);
            view.update(cx, |panel, cx| {
                panel.sync(entry.clone(), title, portal.clone(), cx)
            });
            let id = Portal::panel_id(view);
            if portal.read(cx).panel(id).is_none() && !portal.is_floating(view, cx) {
                // 浮着的面板不在排布里，但还在：别把它收回来
                portal.add_panel(view.clone(), place(&entry), window, cx);
            }
        }
    }
}

/// 存盘的排布里这块面板是哪块：读不到就当是一块不存在的。
fn identity(state: &PanelState) -> Option<(String, String)> {
    let PanelInfo::Panel(info) = &state.info else {
        return None;
    };
    Some((
        info["plugin"].as_str()?.into(),
        info["panel"].as_str()?.into(),
    ))
}

/// 新面板一开始放哪儿：`register_panel` 的 zone 对应 portal 的停靠区，
/// 宽高沿用三区停靠的默认值。
fn place(entry: &PanelEntry) -> PortalTarget {
    let (region, size) = match DockZone::parse(&entry.default_zone) {
        DockZone::Left => (DockPlacement::Left, 280.0),
        DockZone::Right => (DockPlacement::Right, 320.0),
        DockZone::Bottom => (DockPlacement::Bottom, 180.0),
    };
    PortalTarget::region(region).sized(size)
}
