//! 插件界面放进 portal（anycms-gpui 的可自由划分的区域）：插件用
//! `register_panel` 登记的面板各成一页，页签换组、分割、拖动、排布存取
//! 都是 portal 的。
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
//!             let portal = portal::open("workbench", &self.bridge.theme(), window, cx);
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
//! - 用 [`open`] 建的 portal：页签行是下划线样式，页签行上没有放大按钮和
//!   浮出按钮。要换，拿 `portal.options()` 当底改。
//! - 面板跟着登记走，不能在页签上关掉；想让它消失，停用插件。
//! - 排布存盘后，插件不在了的页签下次载入时由对账拿掉，不会留下空页。

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use anycms_gpui::portal::{PanelInfo, PanelState, PortalTarget};
use anycms_gpui::{PortalPanel, TabVariant};
use gpui_kit::base::dock::{Panel, PanelEvent};
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, EventEmitter, FocusHandle, Focusable,
    IntoElement, Render, SharedString, WeakEntity, Window, px, rgb,
};
use pluginkit::PanelEntry;

use crate::bridge::UiBridge;
use crate::dock::{DockAction, DockZone};
use crate::render::{HostView, NavItem};
use crate::surface::{self, Draw, Whole};
use crate::theme::Theme;

type Nav = Rc<RefCell<Vec<crate::render::NavItem>>>;

pub use anycms_gpui::portal::{
    DockAreaState, DockPlacement, PanelId, Portal, PortalDock, PortalGroup, PortalLayout,
    PortalOptions, PortalPanelView,
};
pub use anycms_gpui::{FloatingWindow, Palette};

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

/// 按插件主题建一块放插件界面的 portal：调色板由 [`palette`] 换算，页签行
/// 用下划线样式（`TabVariant::Underline`），页签行上不带放大按钮和浮出
/// 按钮。要改别的选项，拿 `portal.options()` 当底改，别拿
/// `PortalOptions::default()`——那是 anycms-gpui 的默认值，这几项都会变回去。
pub fn open(
    id: impl Into<SharedString>,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) -> Portal {
    let portal = Portal::new(id, palette(theme), window, cx);
    portal.set_options(
        PortalOptions {
            zoom_buttons: false,
            floating: false,
            tab_style: Rc::new(TabVariant::Underline),
            ..portal.options()
        },
        cx,
    );
    portal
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
        surface::follow(cx, host);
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
            surface::hide_nav(&self.host, &self.key(), cx);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        surface::hide_nav(&self.host, &self.key(), cx);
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
        let entry = self.entry.clone();
        let zone = Self::zone(&cx.entity(), self.portal.as_ref(), cx);
        let draw: Rc<Draw<H>> =
            Rc::new(move |bridge, window, cx| bridge.render_panel(&entry, zone, window, cx));
        surface::draw(&self.host, &self.key(), &self.nav, window, cx, &draw)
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

/// 宿主内容在导航表里的界面名：`draw` 里用 [`UiBridge::render_surface`]
/// 收可聚焦控件时交给它，页签切走时这一页才会把条目摘掉。
pub fn host_surface(name: &str) -> String {
    key_of("host", name)
}

enum HostDraw<H: HostView> {
    Bridge(Rc<Draw<H>>),
    Whole(Rc<Whole<H>>),
}

// 手写 Clone：derive 会给 impl 加上 `H: Clone` 约束（同 Sink）。
impl<H: HostView> Clone for HostDraw<H> {
    fn clone(&self) -> Self {
        match self {
            Self::Bridge(draw) => Self::Bridge(Rc::clone(draw)),
            Self::Whole(draw) => Self::Whole(Rc::clone(draw)),
        }
    }
}

/// 宿主自己的内容放进 portal 的一页。两种画法：
///
/// - [`HostPanel::new`]：和插件面板一样只借到宿主的桥，`draw` 里可以放
///   扩展点、日志这类要回投事件的内容，可聚焦控件自动收进这一页自己的导航表。
/// - [`HostPanel::borrow`]：把整个宿主视图借给 `draw`，要用宿主自己的状态
///   画时用这个；插件相关的条目由 `draw` 自己调桥渲染、自己收。
pub struct HostPanel<H: HostView> {
    name: &'static str,
    title: SharedString,
    surface: String,
    draw: HostDraw<H>,
    host: WeakEntity<H>,
    nav: Nav,
    focus: FocusHandle,
}

impl<H: HostView> HostPanel<H> {
    pub fn new(
        name: &'static str,
        title: impl Into<SharedString>,
        host: &Entity<H>,
        draw: impl Fn(&mut UiBridge, &mut Window, &mut Context<H>) -> AnyElement + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        surface::follow(cx, host);
        Self::build(
            name,
            title.into(),
            host.downgrade(),
            HostDraw::Bridge(Rc::new(draw)),
            cx.focus_handle(),
        )
    }

    /// 把整个宿主视图借给 `draw`。宿主在 `draw` 里可以随便用自己的字段。
    pub fn borrow(
        name: &'static str,
        title: impl Into<SharedString>,
        host: &Entity<H>,
        draw: impl Fn(&mut H, &mut Window, &mut Context<H>) -> AnyElement + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        surface::follow(cx, host);
        Self::build(
            name,
            title.into(),
            host.downgrade(),
            HostDraw::Whole(Rc::new(draw)),
            cx.focus_handle(),
        )
    }

    fn build(
        name: &'static str,
        title: SharedString,
        host: WeakEntity<H>,
        draw: HostDraw<H>,
        focus: FocusHandle,
    ) -> Self {
        Self {
            name,
            title,
            surface: key_of("host", name),
            draw,
            host,
            nav: Rc::new(RefCell::new(Vec::new())),
            focus,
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
        Self::register_draw(
            name,
            title,
            host,
            HostDraw::Bridge(Rc::new(draw)),
            portal,
            cx,
        );
    }

    /// [`Self::borrow`] 那种画法的登记，同 [`Self::register`]。
    pub fn register_borrow(
        name: &'static str,
        title: impl Into<SharedString>,
        host: &Entity<H>,
        draw: impl Fn(&mut H, &mut Window, &mut Context<H>) -> AnyElement + 'static,
        portal: &Portal,
        cx: &mut App,
    ) {
        Self::register_draw(
            name,
            title,
            host,
            HostDraw::Whole(Rc::new(draw)),
            portal,
            cx,
        );
    }

    fn register_draw(
        name: &'static str,
        title: impl Into<SharedString>,
        host: &Entity<H>,
        draw: HostDraw<H>,
        portal: &Portal,
        cx: &mut App,
    ) {
        let title: SharedString = title.into();
        let host = host.downgrade();
        portal.register_panel(cx, name, move |state, _window, cx| {
            let saved = match &state.info {
                PanelInfo::Panel(info) => info["title"].as_str().map(str::to_owned),
                _ => None,
            };
            let title: SharedString = saved.unwrap_or_else(|| title.as_ref().to_owned()).into();
            let view = cx
                .new(|cx| Self::build(name, title, host.clone(), draw.clone(), cx.focus_handle()));
            // 载入是宿主自己调的，这时它还在
            if let Some(host) = host.upgrade() {
                view.update(cx, |_, cx| surface::follow(cx, &host));
            }
            view
        });
    }
}

impl<H: HostView> Panel for HostPanel<H> {
    fn panel_name(&self) -> &'static str {
        self.name
    }

    fn set_active(&mut self, active: bool, _window: &mut Window, cx: &mut Context<Self>) {
        if !active {
            surface::hide_nav(&self.host, &self.surface, cx);
        }
    }

    fn on_removed(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        surface::hide_nav(&self.host, &self.surface, cx);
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
        match &self.draw {
            HostDraw::Bridge(draw) => {
                surface::draw(&self.host, &self.surface, &self.nav, window, cx, draw)
            }
            HostDraw::Whole(draw) => surface::borrow(&self.host, window, cx, draw),
        }
    }
}

impl<H: HostView> PortalPanel for HostPanel<H> {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        self.title.clone()
    }
}

/// 把登记着的插件面板对进 portal：新登记的建视图放进去，撤掉的拿掉。
/// 宿主每帧渲染时调一次 [`Self::sync`]。
///
/// 克隆它只是多一个句柄，指的是同一份对账。
pub struct PluginPanels<H: HostView> {
    host: WeakEntity<H>,
    /// 存盘的排布里认面板用的名字，一个应用里各建一套时别重名。
    name: &'static str,
    /// 排布键 → 视图。面板离开排布之后视图留着：存盘的排布靠它重建。
    views: Rc<RefCell<HashMap<String, Entity<PluginPanel<H>>>>>,
}

// 手写 Clone：derive 会给 impl 加上 `H: Clone` 约束（同 Sink）。
impl<H: HostView> Clone for PluginPanels<H> {
    fn clone(&self) -> Self {
        Self {
            host: self.host.clone(),
            name: self.name,
            views: Rc::clone(&self.views),
        }
    }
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

    /// 停靠区自己的手柄导航，并进导航表：每条有面板的停靠区一项收起 / 重开，
    /// 页签组里不是当前页的各一项。条目的归属是 `"dock"`，控件名是
    /// `collapse-zone-<区>`、`expand-<区>`、`tab-<区>-<面板 id>`，动作是
    /// [`NavActivate::Dock`](crate::render::NavActivate::Dock)，宿主确认时调
    /// [`Self::apply`]。宿主每帧在 [`Self::sync`] 之后调。
    pub fn sync_dock_nav(&self, portal: &Portal, bridge: &mut UiBridge, cx: &App) {
        for (zone, placement, name) in [
            (DockZone::Left, DockPlacement::Left, "left"),
            (DockZone::Right, DockPlacement::Right, "right"),
            (DockZone::Bottom, DockPlacement::Bottom, "bottom"),
        ] {
            let panels = portal.panels(placement, cx);
            let mut items = Vec::new();
            if !panels.is_empty() {
                // 收着的停靠区不画面板，这一项是重开它唯一的入口，所以不看开没开都在
                let open = portal.dock(placement, cx).is_none_or(|dock| dock.open);
                items.push(NavItem {
                    panel: "dock".into(),
                    control: if open {
                        format!("collapse-zone-{name}")
                    } else {
                        format!("expand-{name}")
                    },
                    zone: Some(name.into()),
                    activate: crate::render::NavActivate::Dock(DockAction::ToggleZone(zone)),
                    data: None,
                    nav_cols: None,
                });
                // 收着的停靠区不画面板，也没有页签可切
                for id in panels.into_iter().filter(|_| open) {
                    let shown = portal
                        .group_of(id, cx)
                        .is_some_and(|group| portal.active_panel(group, cx) == Some(id));
                    // 只有页签组里还有别的页时才有「切过去」这回事
                    if shown {
                        continue;
                    }
                    let Some(view) = self.at(id) else {
                        continue;
                    };
                    let title = view.read(cx).entry().id.clone();
                    items.push(NavItem {
                        panel: "dock".into(),
                        control: format!("tab-{name}-{title}"),
                        zone: Some(name.into()),
                        activate: crate::render::NavActivate::Dock(DockAction::Tab(
                            zone,
                            view.read(cx).key(),
                        )),
                        data: None,
                        nav_cols: None,
                    });
                }
            }
            bridge.set_surface_nav(&key_of("dock", name), items);
        }
    }

    /// 手柄确认落在停靠区的部件上：收起 / 重开一条停靠区，或者切到一块面板。
    /// `DockAction::Tab` 带的是面板的排布键（[`PluginPanel::key`]）。
    pub fn apply(&self, portal: &Portal, action: &DockAction, window: &mut Window, cx: &mut App) {
        let placement = |zone| match zone {
            DockZone::Left => DockPlacement::Left,
            DockZone::Right => DockPlacement::Right,
            DockZone::Bottom => DockPlacement::Bottom,
        };
        match action {
            DockAction::ToggleZone(zone) => portal.toggle_dock(placement(*zone), window, cx),
            DockAction::Tab(_, key) => {
                if let Some((plugin_id, panel_id)) = key.split_once('\0')
                    && let Some(view) = self.get(plugin_id, panel_id)
                {
                    portal.select_panel(&view, window, cx);
                }
            }
        }
    }

    /// 排布里的这块面板是哪个视图（[`Portal::panels`] 给的编号）。
    pub fn at(&self, panel: PanelId) -> Option<Entity<PluginPanel<H>>> {
        self.views
            .borrow()
            .values()
            .find(|view| Portal::panel_id(view) == panel)
            .cloned()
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
