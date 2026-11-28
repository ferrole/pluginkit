//! 插件面板停靠（PRD「窗体 splitter / 不同 panel 的扩展机制」）。
//!
//! 三区布局：左 / 右（`h_resizable`）+ 底（中心区内 `v_resizable`）；
//! 面板按 `register_panel(id, fn, zone)` 的 `zone` 归区（`left`/`right`/
//! `bottom`，未知值回退 `right`）。宿主自己的内容（库页等）作为 center
//! 传入，插件面板永远停靠在四周——不跟宿主主内容抢版面。
//!
//! 尺寸/开合状态在 [`PanelDockState`]（宿主持有），内部用 `Rc<Cell<_>>`
//! 让点击回调在 `&mut App` 里直接改状态再 notify，宿主视图无需暴露任何
//! trait。`to_json`/`from_json` 供嵌入方持久化。
//!
//! 布局细节（gpui-base resizable 约束）：
//! - 分组子面板数量固定（横 3 / 纵 2），收起的区用 `visible(false)` 占位，
//!   保持 `sizes()` 索引稳定——`on_resize` 按固定下标回写尺寸；
//! - 定宽区加 `.flex_none()`（resizable 文档要求的「旁边有可折叠兄弟」
//!   场景），center 不加，让它吃掉剩余空间。

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

use gpui_kit::assets::IconName;
use gpui_kit::component::resizable::{h_resizable, resizable_panel, v_resizable};
use gpui_kit::{
    ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, SharedString,
    StatefulInteractiveElement, Styled, Window, div, px, rgb, svg,
};

use crate::bridge::UiBridge;
use crate::logs::LOGS_TAB_ID;
use crate::render::UiEventTarget;
use crate::theme::Theme;

/// 停靠区点击回调（`&mut App` 里改共享 Cell + notify 宿主视图）。
type ClickFn = Rc<dyn Fn(&ClickEvent, &mut Window, &mut gpui_kit::App)>;

/// 各区收起/重开的 chevron 语义方向：收起 = 面板倒下的方向
/// （左区向左收、底区向下收），重开 = 展开的方向。
fn collapse_icon(zone: DockZone) -> IconName {
    match zone {
        DockZone::Left => IconName::ChevronLeft,
        DockZone::Right => IconName::ChevronRight,
        DockZone::Bottom => IconName::ChevronDown,
    }
}

fn expand_icon(zone: DockZone) -> IconName {
    match zone {
        DockZone::Left => IconName::ChevronRight,
        DockZone::Right => IconName::ChevronLeft,
        DockZone::Bottom => IconName::ChevronUp,
    }
}

/// 弱化发丝线（原 `hairline | 0x66` 手拼收编进 Theme.hairline_rgba）。
fn hairline_alpha(theme: &Theme) -> gpui_kit::Rgba {
    gpui_kit::rgba(theme.hairline_rgba())
}

/// dock 自身部件的导航动作（宿主 confirm 时调 [`PanelDockState::apply_action`]）。
#[derive(Debug, Clone)]
pub enum DockAction {
    /// 收起/展开一个区（标题条 chevron 与重开条同一动作）。
    ToggleZone(DockZone),
    /// 切到该区的某个面板 tab。
    Tab(DockZone, String),
}

/// 区的持久化/元素 id 键（"left"/"right"/"bottom"）。
fn zone_key(zone: DockZone) -> &'static str {
    match zone {
        DockZone::Left => "left",
        DockZone::Right => "right",
        DockZone::Bottom => "bottom",
    }
}

/// 24×24 圆角图标按钮：底色/图标色 hover 提亮（svg 继承 text_color，
/// 主题换色自动生效；与 anyemu 图标按钮同一惯例）。
/// 24×24 圆角图标按钮：hover 提亮底色，图标色 hover 同步提亮。
/// `nav`= Some((bridge, 动作)) 时登记进导航表（手柄可聚焦，聚焦画
/// overlay 环）；确认由宿主走 NavActivate::Dock 分支。
/// 坑：gpui svg 在元素自身 `style.text.color` 为 None 时画不出内容——
/// **继承色不算**，`text_color` 必须直接放 svg 上；hover 变色因此走
/// `group`/`group_hover`（容器是 group，svg 挂 group_hover 换色）。
fn icon_btn(
    theme: &Theme,
    bridge: &UiBridge,
    id: &str,
    icon: IconName,
    nav: Option<(DockAction, &'static str)>,
    on_click: ClickFn,
) -> gpui_kit::AnyElement {
    let focused = nav.is_some() && {
        bridge
            .nav_focus
            .as_ref()
            .is_some_and(|f| f.0 == "dock" && f.1 == id)
    };
    if let Some((a, zone)) = nav {
        bridge.nav_sink.borrow_mut().push(crate::render::NavItem {
            panel: "dock".into(),
            control: id.to_string(),
            zone: Some(zone.to_string()),
            activate: crate::render::NavActivate::Dock(a),
            data: None,
            nav_cols: None,
        });
    }
    // hover 底色 / group_hover 图标色先取值再进闭包（'static，不能借 &Theme）
    let hover_bg = gpui_kit::rgba(theme.hairline_rgba());
    let icon_muted = rgb(theme.text_muted);
    let icon_hover = rgb(theme.text);
    let el = div()
        .id(SharedString::from(format!("dock-{id}")))
        .group("dock-icon-btn")
        .size(px(24.0))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(6.0))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_click(move |e, w, cx| on_click(e, w, cx))
        .child(
            svg()
                .path(icon.path())
                .size(px(14.0))
                .flex_shrink_0()
                .text_color(icon_muted)
                .group_hover("dock-icon-btn", move |s| s.text_color(icon_hover)),
        )
        .into_any_element();
    if focused {
        crate::render::focus_overlay(el, theme)
    } else {
        el
    }
}

/// 停靠区。与 `register_panel` 第三参的字符串一一对应。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DockZone {
    Left,
    Right,
    Bottom,
}

impl DockZone {
    /// 解析脚本声明的 zone 字符串；未知值回退 Right（协议宽容：
    /// 渲染位置不是数据，插件拼错 zone 不至于面板消失）。
    pub fn parse(zone: &str) -> Self {
        match zone {
            "left" => DockZone::Left,
            "bottom" => DockZone::Bottom,
            _ => DockZone::Right,
        }
    }
}

/// 单区共享状态：Cell 让 `&mut App` 里的点击回调能直接改。
struct ZoneState {
    size: Cell<f32>,
    open: Cell<bool>,
}

impl ZoneState {
    fn new(size: f32) -> Self {
        Self {
            size: Cell::new(size),
            open: Cell::new(true),
        }
    }
}

/// 停靠布局状态（宿主持有一份，跨渲染存活）。克隆共享同一份状态。
#[derive(Clone, Default)]
pub struct PanelDockState {
    inner: Option<Rc<DockShared>>,
}

struct DockShared {
    left: ZoneState,
    right: ZoneState,
    bottom: ZoneState,
    /// 每区当前激活的面板 id（多面板 tab 化）；RefCell——只在 UI 线程碰。
    active: std::cell::RefCell<HashMap<&'static str, String>>,
}

impl PanelDockState {
    pub fn new() -> Self {
        Self {
            inner: Some(Rc::new(DockShared {
                left: ZoneState::new(280.0),
                right: ZoneState::new(320.0),
                bottom: ZoneState::new(180.0),
                active: std::cell::RefCell::new(HashMap::new()),
            })),
        }
    }

    fn shared(&self) -> &Rc<DockShared> {
        self.inner.as_ref().expect("PanelDockState 未初始化")
    }

    fn zone(&self, zone: DockZone) -> &ZoneState {
        let s = self.shared();
        match zone {
            DockZone::Left => &s.left,
            DockZone::Right => &s.right,
            DockZone::Bottom => &s.bottom,
        }
    }

    /// 导航确认落点：dock 部件动作（收起/重开/tab 切换）。与鼠标点击
    /// 共享同一状态通路（Cell/RefCell + notify 由宿主做）。
    pub fn apply_action(&self, action: DockAction) {
        match action {
            DockAction::ToggleZone(zone) => {
                let zs = self.zone(zone);
                zs.open.set(!zs.open.get());
            }
            DockAction::Tab(zone, pid) => self.set_active_tab(zone, pid),
        }
    }

    /// 该区当前激活的面板 id（无记录/记录已失效由调用方回退首个）。
    fn active_tab(&self, zone: DockZone) -> Option<String> {
        self.shared().active.borrow().get(zone_key(zone)).cloned()
    }

    /// 记住该区激活的面板（tab 点击；随布局持久化）。
    fn set_active_tab(&self, zone: DockZone, panel_id: String) {
        self.shared()
            .active
            .borrow_mut()
            .insert(zone_key(zone), panel_id);
    }

    /// 持久化（嵌入方落盘；开合状态 + 用户拖出的尺寸 + 每区激活 tab）。
    pub fn to_json(&self) -> serde_json::Value {
        let s = self.shared();
        let active = s.active.borrow();
        serde_json::json!({
            "left": { "size": s.left.size.get(), "open": s.left.open.get() },
            "right": { "size": s.right.size.get(), "open": s.right.open.get() },
            "bottom": { "size": s.bottom.size.get(), "open": s.bottom.open.get() },
            "active": {
                "left": active.get("left"),
                "right": active.get("right"),
                "bottom": active.get("bottom"),
            },
        })
    }

    /// 从持久化数据恢复；缺字段/坏值静默用默认。
    pub fn from_json(v: &serde_json::Value) -> Self {
        let state = Self::new();
        let s = state.shared();
        let read = |zone: &serde_json::Value, zs: &ZoneState| {
            if let Some(size) = zone.get("size").and_then(serde_json::Value::as_f64) {
                zs.size.set(size as f32);
            }
            if let Some(open) = zone.get("open").and_then(serde_json::Value::as_bool) {
                zs.open.set(open);
            }
        };
        if let Some(z) = v.get("left") {
            read(z, &s.left);
        }
        if let Some(z) = v.get("right") {
            read(z, &s.right);
        }
        if let Some(z) = v.get("bottom") {
            read(z, &s.bottom);
        }
        // 每区激活 tab（坏值/缺失静默跳过——渲染侧回退首个面板）
        if let Some(a) = v.get("active").and_then(serde_json::Value::as_object) {
            let mut active = s.active.borrow_mut();
            for key in ["left", "right", "bottom"] {
                if let Some(id) = a.get(key).and_then(serde_json::Value::as_str) {
                    active.insert(key, id.to_string());
                }
            }
        }
        state
    }
}

/// 停靠布局整体渲染。`center` 是宿主自己的主内容（库页等）。
///
/// 没有任何插件面板时原样返回 `center`（停靠壳零开销）。
pub fn render_docked<V: UiEventTarget>(
    bridge: &mut UiBridge,
    state: &PanelDockState,
    panels: &[pluginkit::PanelEntry],
    // 宿主持有的日志视图（devtools P1-C）：Some 时底区追加内置
    // 「插件日志」tab（crate::logs::LOGS_TAB_ID）。
    logs: Option<&crate::logs::LogsView>,
    center: gpui_kit::AnyElement,
    window: &mut Window,
    cx: &mut Context<V>,
) -> gpui_kit::AnyElement {
    let in_zone = |z: DockZone| panels.iter().any(|p| DockZone::parse(&p.default_zone) == z);
    let has_left = in_zone(DockZone::Left);
    let has_right = in_zone(DockZone::Right);
    let has_bottom = in_zone(DockZone::Bottom) || logs.is_some();
    if !has_left && !has_right && !has_bottom {
        // 无停靠区的帧同样要收尾发布（take 清场）：nav_items 必须逐帧
        // 整表重建——停在上一帧的内容会让宿主的帧后并回（插件库视图条
        // 目，见 anyemu GameView 库分支）每帧重复累积。
        bridge.publish_nav_items();
        return center;
    }
    let left_visible = state.zone(DockZone::Left).open.get() && has_left;
    let right_visible = state.zone(DockZone::Right).open.get() && has_right;
    let bottom_visible = state.zone(DockZone::Bottom).open.get() && has_bottom;

    // 导航登记表按帧重建（dock 部件 + 插件树控件交错收集进 nav_sink，
    // 结尾发布；render_modal 同帧追加的控件也计入）
    bridge.nav_sink.borrow_mut().clear();
    // 主题快照取一次：本帧 dock 部件全用它，插件面板渲染在桥内自行取
    let theme = bridge.theme();
    let view = cx.entity();

    // 开/合一个区：改共享 Cell + notify。克隆宿主视图弱引用不可行
    // （WeakEntity.update 也要 &mut App），这里强引用够用——窗口关了
    // 整棵 UI 树也没了。
    let toggle = |st: &PanelDockState, zone: DockZone| -> ClickFn {
        let st = st.clone();
        let view = view.clone();
        Rc::new(
            move |_: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
                let zs = st.zone(zone);
                zs.open.set(!zs.open.get());
                view.update(cx, |_, cx| cx.notify());
            },
        )
    };
    let small_btn =
        |bridge: &UiBridge,
         id: &str,
         icon: IconName,
         nav: Option<(DockAction, &'static str)>,
         on_click: ClickFn|
         -> gpui_kit::AnyElement { icon_btn(&theme, bridge, id, icon, nav, on_click) };

    // tab 点击：记住该区激活面板 + notify。与 toggle 同机制（共享 Cell/
    // RefCell + 强引用 view）。
    let tab_click = |st: &PanelDockState, zone: DockZone, panel_id: String| -> ClickFn {
        let st = st.clone();
        let view = view.clone();
        Rc::new(
            move |_: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
                st.set_active_tab(zone, panel_id.clone());
                view.update(cx, |_, cx| cx.notify());
            },
        )
    };

    // ---- 区内容：单 tab 带标题条；多 tab 化（VS Code 底板样式）----
    // tab 泛化为「插件面板 + 宿主内置项」：底区可追加内置「插件日志」
    //（宿主传 Some(&LogsView) 时），归属 dock 但不占插件面板名单。
    struct ZoneTabDef {
        id: String,
        label: String,
        /// true = 内置日志 tab（渲染走 LogsView，不走插件 render fn）
        logs: bool,
    }
    let mut make_zone_content = |zone: DockZone| -> gpui_kit::AnyElement {
        let mine: Vec<&pluginkit::PanelEntry> = panels
            .iter()
            .filter(|p| DockZone::parse(&p.default_zone) == zone)
            .collect();
        let logs_here = zone == DockZone::Bottom && logs.is_some();
        let mut tabs: Vec<ZoneTabDef> = mine
            .iter()
            .map(|p| {
                let plugin_name = bridge
                    .host
                    .manifest_of(&p.plugin_id)
                    .map(|m| m.name.clone())
                    .unwrap_or_else(|| p.plugin_id.clone());
                // 同一插件在本区有多个面板时标签才带面板 id，否则 tab 全重名分不清
                let name_duplicated =
                    mine.iter().filter(|q| q.plugin_id == p.plugin_id).count() > 1;
                let label = if name_duplicated {
                    format!("{plugin_name} · {}", p.id)
                } else {
                    plugin_name
                };
                ZoneTabDef {
                    id: p.id.clone(),
                    label,
                    logs: false,
                }
            })
            .collect();
        if logs_here {
            tabs.push(ZoneTabDef {
                id: LOGS_TAB_ID.to_string(),
                label: "插件日志".to_string(),
                logs: true,
            });
        }
        let mut col = div().flex().flex_col().flex_1().min_h_0();
        if tabs.is_empty() {
            return col.into_any_element();
        }

        // 惰性构造：两个分支各用一个（AnyElement 不可 Copy）
        let collapse = || {
            small_btn(
                bridge,
                &format!("collapse-zone-{}", zone_key(zone)),
                collapse_icon(zone),
                Some((DockAction::ToggleZone(zone), zone_key(zone))),
                toggle(state, zone),
            )
        };

        if tabs.len() > 1 {
            // ---- tab 条：激活项 text 色 + accent 下划线，激活面板独占内容区
            // （纵向堆叠会把区高摊薄，多面板场景 tab 是更专业的形态）----
            let active_id = state
                .active_tab(zone)
                .filter(|id| tabs.iter().any(|t| &t.id == id))
                .unwrap_or_else(|| tabs[0].id.clone());
            let mut bar = div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(2.0))
                .h(px(28.0))
                .px(px(6.0))
                .border_b_1()
                .border_color(hairline_alpha(&theme));
            if zone == DockZone::Left {
                // 收起控件贴 dock 边（同单面板标题条的铁律）
                bar = bar.child(collapse());
            }
            for t in &tabs {
                let is_active = t.id == active_id;
                // 'static 闭包在构造期生成（捕获 state 的克隆 + tab id）
                let on_tab = tab_click(state, zone, t.id.clone());
                let tab_control = format!("tab-{}-{}", zone_key(zone), t.id);
                bridge.nav_sink.borrow_mut().push(crate::render::NavItem {
                    panel: "dock".into(),
                    control: tab_control.clone(),
                    zone: Some(zone_key(zone).to_string()),
                    activate: crate::render::NavActivate::Dock(DockAction::Tab(zone, t.id.clone())),
                    data: None,
                    nav_cols: None,
                });
                let focused = bridge
                    .nav_focus
                    .as_ref()
                    .is_some_and(|f| f.0 == "dock" && f.1 == tab_control);
                // hover 文字色先取值（'static 闭包不能借 &Theme）
                let hover_text = rgb(theme.text);
                let mut tab = div()
                    .id(SharedString::from(format!(
                        "dock-tab-{}-{}",
                        zone_key(zone),
                        t.id
                    )))
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(px(26.0))
                    .px(px(8.0))
                    .rounded(px(6.0))
                    .cursor_pointer()
                    .text_color(rgb(if is_active {
                        theme.text
                    } else {
                        theme.text_muted
                    }))
                    .hover(move |s| s.text_color(hover_text))
                    .on_click(move |e, w, cx| on_tab(e, w, cx));
                if is_active {
                    // accent 下划线标识激活 tab（alpha 走 Theme.accent_strong）
                    tab = tab
                        .border_b_2()
                        .border_color(gpui_kit::rgba(theme.accent_rgba()));
                }
                if focused {
                    // 手柄聚焦 tab：accent 描边（tab 自身无 accent 边框，不冲突）
                    tab = tab.border_2().border_color(rgb(theme.accent));
                }
                bar = bar.child(
                    tab.child(
                        div()
                            .truncate()
                            .text_size(px(11.0))
                            .font_weight(if is_active {
                                gpui_kit::FontWeight::MEDIUM
                            } else {
                                gpui_kit::FontWeight::NORMAL
                            })
                            .child(t.label.clone()),
                    ),
                );
            }
            if zone != DockZone::Left {
                // flex_1 空段把收起 chevron 顶到右端（贴 dock 边）
                bar = bar.child(div().min_w_0().flex_1()).child(collapse());
            }
            col = col.child(bar);
            let active = tabs.iter().find(|t| t.id == active_id).unwrap();
            col = col.child(if active.logs {
                logs.expect("logs tab 存在则 logs 必为 Some")
                    .render(&theme, &view, window, cx)
            } else {
                let p = mine.iter().find(|p| p.id == active_id).unwrap();
                bridge.render_panel(p, zone_key(zone), window, cx)
            });
            return col.into_any_element();
        }

        let single = &tabs[0];
        // tab 标题条：小号弱化标题 + 方向语义的收起 chevron。
        // UX 铁律：收起控件贴着它控制的 dock 边（左区贴左、其余贴右），
        // 与收起后出现的重开条位置对齐——点击前后按钮不跳位。
        // 拖窄分区时标题必须能缩（min_w_0 + truncate 截断号），否则
        // flex min-width:auto 会让文本把收起按钮挤出可视区。
        let title_el = div()
            .min_w_0()
            .flex_1()
            .truncate()
            .text_size(px(10.0))
            .font_weight(gpui_kit::FontWeight::MEDIUM)
            .text_color(rgb(theme.text_muted))
            .child(single.label.clone());
        let collapse = small_btn(
            bridge,
            &format!("collapse-zone-{}", zone_key(zone)),
            collapse_icon(zone),
            Some((DockAction::ToggleZone(zone), zone_key(zone))),
            toggle(state, zone),
        );
        let header = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .h(px(28.0))
            .px(px(8.0));
        let header = if zone == DockZone::Left {
            header.child(collapse).child(title_el)
        } else {
            // 标题 flex_1 占满中段，按钮自然落在右端（无需 justify_between）
            header.child(title_el).child(collapse)
        };
        col = col.child(header);
        col = col.child(if single.logs {
            logs.expect("logs tab 存在则 logs 必为 Some")
                .render(&theme, &view, window, cx)
        } else {
            let p = mine.first().unwrap();
            bridge.render_panel(p, zone_key(zone), window, cx)
        });
        col.into_any_element()
    };
    // 收起的区跳过内容构建：不调插件 render fn、不登记导航项——否则
    // 隐藏控件仍在导航序列里，手柄会「聚焦」到看不见的面板上（实测踩坑）
    let left_content = if left_visible {
        make_zone_content(DockZone::Left)
    } else {
        div().into_any_element()
    };
    let right_content = if right_visible {
        make_zone_content(DockZone::Right)
    } else {
        div().into_any_element()
    };
    let bottom_content = if bottom_visible {
        make_zone_content(DockZone::Bottom)
    } else {
        div().into_any_element()
    };

    // 中心区：宿主主内容 + 收起区的重开边条（flex 兄弟，非绝对定位）。
    // 左/右：竖条贴缘（细描边 + 顶部 chevron）；底：横条贴底（chevron + 标签）。
    let mut center_col = div().flex().flex_col().flex_1().min_w_0().min_h_0().child(
        // center 同样硬裁剪：宿主内容溢出不脏插件面板（分区壳统一约定）。
        // min_w_0 必须——flex 子项默认 min-width:auto，宿主里的长文本
        // 会用 min-content 宽把 wrapper 撑破，flex_1 约束失效、overflow
        // 也无从裁起（同区标题条截断一个道理）。
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .child(center),
    );
    if has_bottom && !bottom_visible {
        // 重开条控件贴右缘——与底区标题条的收起 chevron（也在右缘）同位，
        // 展开/收起往返按钮不跳位。
        center_col = center_col.child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(4.0))
                .h(px(26.0))
                .px(px(6.0))
                .w_full()
                .border_t_1()
                .border_color(hairline_alpha(&theme))
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(rgb(theme.text_muted))
                        .child("插件面板"),
                )
                .child(small_btn(
                    bridge,
                    "expand-bottom",
                    expand_icon(DockZone::Bottom),
                    Some((DockAction::ToggleZone(DockZone::Bottom), "bottom")),
                    toggle(state, DockZone::Bottom),
                )),
        );
    }
    let mut center_wrap = div().flex().flex_row().flex_1().min_w_0().min_h_0();
    if has_left && !left_visible {
        center_wrap = center_wrap.child(
            div()
                .w(px(26.0))
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(8.0))
                .border_r_1()
                .border_color(hairline_alpha(&theme))
                .child(small_btn(
                    bridge,
                    "expand-left",
                    expand_icon(DockZone::Left),
                    Some((DockAction::ToggleZone(DockZone::Left), "left")),
                    toggle(state, DockZone::Left),
                )),
        );
    }
    center_wrap = center_wrap.child(center_col);
    if has_right && !right_visible {
        center_wrap = center_wrap.child(
            div()
                .w(px(26.0))
                .h_full()
                .flex()
                .flex_col()
                .items_center()
                .pt(px(8.0))
                .border_l_1()
                .border_color(hairline_alpha(&theme))
                .child(small_btn(
                    bridge,
                    "expand-right",
                    expand_icon(DockZone::Right),
                    Some((DockAction::ToggleZone(DockZone::Right), "right")),
                    toggle(state, DockZone::Right),
                )),
        );
    }

    // ---- 横向分组：左 | 中心+底 | 右（子面板数量固定 3，收起 visible 占位）----
    let h_sizes = state.clone();
    let v_sizes = state.clone();
    let shell = h_resizable("plugindock-h")
        .on_resize(move |rs, _w, cx| {
            let s = h_sizes.shared();
            if let Some(v) = rs.read(cx).sizes().first() {
                s.left.size.set(f32::from(v));
            }
            if let Some(v) = rs.read(cx).sizes().get(2) {
                s.right.size.set(f32::from(v));
            }
        })
        .child(
            resizable_panel()
                .visible(left_visible)
                .size(px(state.zone(DockZone::Left).size.get()))
                .flex_none()
                .size_range(px(180.0)..px(560.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        // 硬裁剪：插件内容再怎么失控也不越过本区分隔线
                        //（加在内层，不占 resizable_panel 本体——那边
                        // overflow_hidden 会裁掉 resize 手柄）
                        .overflow_hidden()
                        .child(left_content),
                ),
        )
        .child(
            // 纵向分组：中心 | 底（子面板数量固定 2）
            resizable_panel().child(
                v_resizable("plugindock-v")
                    .on_resize(move |rs, _w, cx| {
                        if let Some(v) = rs.read(cx).sizes().get(1) {
                            v_sizes.shared().bottom.size.set(f32::from(v));
                        }
                    })
                    .child(resizable_panel().child(center_wrap))
                    .child(
                        resizable_panel()
                            .visible(bottom_visible)
                            .size(px(state.zone(DockZone::Bottom).size.get()))
                            .flex_none()
                            .size_range(px(80.0)..px(460.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .flex_1()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(bottom_content),
                            ),
                    ),
            ),
        )
        .child(
            resizable_panel()
                .visible(right_visible)
                .size(px(state.zone(DockZone::Right).size.get()))
                .flex_none()
                .size_range(px(180.0)..px(560.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .flex_1()
                        .min_h_0()
                        .overflow_hidden()
                        .child(right_content),
                ),
        )
        .into_any_element();

    // 发布本帧导航登记表（含 dock 部件 + 插件树控件）
    bridge.nav_items = std::mem::take(&mut *bridge.nav_sink.borrow_mut());
    shell
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zone_parse_maps_and_falls_back() {
        assert_eq!(DockZone::parse("left"), DockZone::Left);
        assert_eq!(DockZone::parse("bottom"), DockZone::Bottom);
        assert_eq!(DockZone::parse("right"), DockZone::Right);
        // 未知 zone 回退 right（协议宽容：渲染位置不是数据）
        assert_eq!(DockZone::parse("header"), DockZone::Right);
    }

    #[test]
    fn state_json_roundtrip() {
        let st = PanelDockState::new();
        st.zone(DockZone::Left).size.set(333.0);
        st.zone(DockZone::Bottom).open.set(false);
        let restored = PanelDockState::from_json(&st.to_json());
        assert_eq!(restored.zone(DockZone::Left).size.get(), 333.0);
        assert!(!restored.zone(DockZone::Bottom).open.get());
        assert!(restored.zone(DockZone::Right).open.get());
        // 未触碰的字段保持默认
        assert!((restored.zone(DockZone::Right).size.get() - 320.0).abs() < 1e-6);
    }

    #[test]
    fn state_from_bad_json_uses_defaults() {
        let restored = PanelDockState::from_json(&serde_json::json!({
            "left": { "size": "not-a-number", "open": true },
            "right": { "size": -5.0 },
        }));
        assert!(restored.zone(DockZone::Left).open.get());
        // 坏尺寸被忽略 → 默认 280；负尺寸原样收（渲染侧 size_range 钳制）
        assert!((restored.zone(DockZone::Left).size.get() - 280.0).abs() < 1e-6);
    }
}
