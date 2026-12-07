//! UI 描述树 → gpui 元素渲染器 + 事件回环 sink。
//!
//! 控件到 gpui-kit 组件的映射：
//! - text → 样式化 div；button → component Button（primary/danger 变体）；
//! - toggle → Switch（受控：树是唯一真源，点击回投 Toggle）；
//! - select → 分段按钮组（padnav 友好，显示 label、点击回投 Change(value)）；
//! - input/slider → component Input/Slider，实体由桥接层惰性创建并订阅。

use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::{
    App, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, StyledImage, Window, div, img, px, rgb, svg,
};

use crate::dock::DockAction;
use crate::theme::Theme;
use crate::tree::{
    ButtonKind, UiAlign, UiEvent, UiEventKind, UiJustify, UiNode, UiObjectFit, UiSpacing,
};

/// 实现 `UiEventTarget` 的宿主视图：sink 事件最终落到这个回调。
/// 实现里通常做：`bridge.dispatch_standard(ev, cx)`（`ui_event` 按界面归属
/// 定向投递给插件）。
pub trait UiEventTarget: Render + 'static {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>);
}

/// 单独重绘的插件界面（portal 里的面板、宿主放进 portal 的内容）借它渲染
/// 的宿主视图。界面在自己的更新里借宿主视图：插件函数、控件实体、事件
/// 回投都和宿主自己渲染时一样，宿主的 `on_ui_event` 照常收到事件。
pub trait HostView: UiEventTarget {
    fn bridge(&self) -> &crate::bridge::UiBridge;
    fn bridge_mut(&mut self) -> &mut crate::bridge::UiBridge;
}

/// 事件回环句柄：渲染期闭包捕获，点击/变化时把事件送回宿主视图。
pub struct Sink<V: UiEventTarget> {
    /// 面板 id（事件路由 + 导航登记表键）。
    pub(crate) panel: String,
    view: gpui_kit::WeakEntity<V>,
}

// 手写 Clone：derive 会给 impl 加上 `V: Clone` 约束，导致 `sink.clone()`
// 退化为克隆 `&Sink` 引用，闭包捕获引用违反 'static。
impl<V: UiEventTarget> Clone for Sink<V> {
    fn clone(&self) -> Self {
        Self {
            panel: self.panel.clone(),
            view: self.view.clone(),
        }
    }
}

impl<V: UiEventTarget> Sink<V> {
    pub fn new(panel: impl Into<String>, view: &gpui_kit::Entity<V>) -> Self {
        Self {
            panel: panel.into(),
            view: view.downgrade(),
        }
    }

    pub fn emit(&self, control: impl Into<String>, kind: UiEventKind, cx: &mut App) {
        self.emit_with_data(control, kind, None, cx);
    }

    /// 仅请求宿主视图重渲染、不产生 ui_event。tabs/chip_row 的纯本地视图
    /// 态（激活 tab、折叠展开）切换走这里：本地状态改完 notify 一帧生效，
    /// 脚本没订阅事件也不影响切换。
    pub fn notify(&self, cx: &mut App) {
        if let Some(view) = self.view.upgrade() {
            view.update(cx, |_, cx| cx.notify());
        }
    }

    /// 带 `data` 的事件（button 等节点声明的业务透传字段）。无 data 的
    /// 控件走 [`Self::emit`]，payload 与旧版完全一致。
    pub fn emit_with_data(
        &self,
        control: impl Into<String>,
        kind: UiEventKind,
        data: Option<serde_json::Value>,
        cx: &mut App,
    ) {
        let Some(view) = self.view.upgrade() else {
            return; // 面板所在窗口已关闭
        };
        let ev = self.event(control, kind, data);
        view.update(cx, |target, cx| target.on_ui_event(ev, cx));
    }

    /// 在宿主视图自己的更新里回投事件用：那里不能再 update 同一个视图（GPUI 报重复租用）。
    pub fn event(
        &self,
        control: impl Into<String>,
        kind: UiEventKind,
        data: Option<serde_json::Value>,
    ) -> UiEvent {
        UiEvent {
            panel: self.panel.clone(),
            control: control.into(),
            kind,
            data,
        }
    }
}

/// 宿主私有控件（`x_*`）渲染器：桥渲染 `UiNode::Custom` 时查注册表命中
/// 即交给它。返回 `None` 表示「注册表认识这个名字，但渲染器不处理该
/// 节点」——桥画错误占位，与「未注册」区分文案。
///
/// 为什么是 `Arc<dyn Fn>` 而非 roadmap 草图里的 `fn` 指针：宿主渲染器
/// 几乎必然要捕获宿主状态（模拟器画面快照、波形数据），`fn` 指针无法
/// 捕获；`Arc` 让注册表持有、渲染期按节点克隆，且不要求 Send/Sync
/// （gpui 实体是 Rc 系，宿主闭包捕获实体是常态）。
pub type NodeRenderer = Arc<dyn Fn(&mut NodeCtx<'_>) -> Option<gpui_kit::AnyElement>>;

/// 事件回投的抹型 sink（可克隆）：NodeRenderer 不见宿主视图类型 `V`
/// （注册表在桥里，生命周期跨视图类型），渲染期由桥从 `Sink<V>` 现造一份。
/// 可克隆是硬需求——宿主渲染器返回的元素里的 `on_click` 等闭包在渲染帧
/// 之后才触发，彼时 `NodeCtx` 本体已不存在，闭包只能捕获这个句柄。
/// NodeEmit 内部的抹型回投闭包。
type ErasedEmitFn = Arc<dyn Fn(&str, UiEventKind, Option<serde_json::Value>, &mut App)>;

#[derive(Clone)]
pub struct NodeEmit {
    panel: String,
    emit: ErasedEmitFn,
}

impl NodeEmit {
    pub(crate) fn new<V: UiEventTarget>(panel: &str, sink: &Sink<V>) -> Self {
        let sink = sink.clone();
        Self {
            panel: panel.to_string(),
            emit: Arc::new(
                move |control: &str,
                      kind: UiEventKind,
                      data: Option<serde_json::Value>,
                      cx: &mut App| {
                    sink.emit_with_data(control.to_string(), kind, data, cx)
                },
            ),
        }
    }

    /// 事件回投的面板 id（宿主侧调试/日志用）。
    pub fn panel(&self) -> &str {
        &self.panel
    }

    /// 回投事件到插件 `ui_event` 钩子（同 [`Sink::emit`]）。`cx` 由调用方
    /// 的交互闭包自带（gpui `on_click` 第三参）。
    pub fn emit(&self, control: impl Into<String>, kind: UiEventKind, cx: &mut App) {
        self.emit_with_data(control, kind, None, cx);
    }

    /// 回投带 `data` 的事件（同 [`Sink::emit_with_data`]）。
    pub fn emit_with_data(
        &self,
        control: impl Into<String>,
        kind: UiEventKind,
        data: Option<serde_json::Value>,
        cx: &mut App,
    ) {
        (self.emit)(control.into().as_str(), kind, data, cx);
    }
}

/// 宿主私有控件的渲染上下文：NodeRenderer 闭包的全部输入。
pub struct NodeCtx<'a> {
    /// 节点原始属性（完整 object map，含 type；语义由宿主定义，桥不校验）。
    pub attrs: &'a serde_json::Value,
    /// 节点声明的 id（脚本写了才有；事件回投用它做控件定位）。
    pub id: Option<&'a str>,
    /// 事件回投的面板 id（= 当前渲染的 panel/modal/page id）。
    pub panel: &'a str,
    /// gpui 窗口（创建实体、量布局用）。
    pub window: &'a mut Window,
    /// gpui 应用上下文（Context<V> 抹型后的 App 引用）。
    pub cx: &'a mut App,
    /// 事件回投句柄：克隆进 on_click 等延迟闭包，别在渲染期直接调。
    pub emit: NodeEmit,
}

/// 手柄/键盘导航登记表：渲染期按视觉顺序登记可交互控件（Button/Toggle/
/// Item、select 整组、slider、input；scroll 仅作容器不进表），宿主据它建
/// 光标表——confirm 走 on_ui_event 与鼠标点击同一命令路径。focus 是宿主
/// 设置的聚焦项（画环）。
pub struct NavRegistry<'a> {
    /// RefCell：dock 部件与插件树控件交错登记（都持有 bridge 的借用），
    /// 短借用避免与 render_panel 的 &mut 冲突。
    pub items: &'a std::cell::RefCell<Vec<NavItem>>,
    pub focus: &'a Option<(String, String)>,
    /// 当前渲染的停靠区（插件控件随所在区标记；独立渲染为 None）。
    pub zone: Option<&'static str>,
    /// 聚焦条目绘制 bounds 的捕获槽（桥共享 Rc；纯渲染器/测试传 None）。
    /// 聚焦元素渲染期用 on_children_prepainted 写入 (panel, bounds)，
    /// 宿主滚动跟随据此把卡片滚进视口（anyemu PluginCenter）。
    pub focused_bounds: Option<crate::bridge::FocusedBoundsSlot>,
}

impl NavRegistry<'_> {
    /// 该控件是否为聚焦项；是则登记并返回 true。
    pub(crate) fn register(
        &mut self,
        panel: &str,
        control: &str,
        activate: NavActivate,
        nav_cols: Option<usize>,
    ) -> bool {
        self.register_with(panel, control, activate, None, nav_cols)
    }

    /// 带事件 data 的登记（button 用）：手柄 confirm 走与鼠标点击同一
    /// 命令路径，data 必须同行携带，否则带 data 的按钮经手柄激活会丢载荷。
    /// `nav_cols`：所在网格容器的列数（Grid 子树渲染期传入，非网格 None）。
    pub(crate) fn register_with(
        &mut self,
        panel: &str,
        control: &str,
        activate: NavActivate,
        data: Option<serde_json::Value>,
        nav_cols: Option<usize>,
    ) -> bool {
        let focused = self.focus.as_ref() == Some(&(panel.to_string(), control.to_string()));
        self.items.borrow_mut().push(NavItem {
            panel: panel.to_string(),
            control: control.to_string(),
            zone: self.zone.map(str::to_string),
            activate,
            data,
            nav_cols,
        });
        focused
    }
}

/// 一条可导航控件的确认行为：confirm 时宿主按它构造 UiEventKind。
/// Button 的 opens_modal 已在点击时转 OpenModal（宿主拦截），导航确认
/// 走 Click 同样会被拦截，无需单列。
#[derive(Debug, Clone, PartialEq)]
pub struct NavItem {
    pub panel: String,
    pub control: String,
    /// 所在停靠区（dock 部件与面板控件都标——收起/展开后光标按区重定位）。
    pub zone: Option<String>,
    pub activate: NavActivate,
    /// Click 激活时回投的事件 data（与树里按钮声明的 data 同源；
    /// 手柄 confirm 构造 UiEvent 时带上）。
    pub data: Option<serde_json::Value>,
    /// 所在网格容器的列数（Grid 节点子树自动打标，最近祖先 Grid 优先）。
    /// 方向键 2D 步进据此算 ±cols（`padnav::grid_nav_step`）；None =
    /// 非网格条目，线性 ±1。
    pub nav_cols: Option<usize>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum NavActivate {
    Click,
    /// 开关：确认 = 取反。携带树里当前的 checked（状态唯一真源是树）。
    Toggle(bool),
    /// 选项组：确认 = 切到下一选项（环绕），发出 Change(下一项 value)。
    /// 携带全部 (value, label) 与当前选中 value（状态唯一真源是树）。
    Select {
        options: Vec<(String, String)>,
        current: Option<String>,
    },
    /// 滑杆：聚焦后 ←→ 调值（步进 range/20），确认无动作。
    Slider {
        value: f64,
        min: f64,
        max: f64,
    },
    /// 输入框（roadmap §4.6）：confirm 语义 = 仅聚焦 / 取消聚焦，**不产生
    /// UiEvent**（保守方案）。为什么：input 的确认语义若是 Change 重投，
    /// 手柄用户在导航光标扫过输入框时一按确认就会把（旧树值或空值）当
    /// 「新值」回投给插件，等于隐式提交——误触发改值无法撤回。聚焦本身
    /// 由宿主落地：拿到此变体后宿主给 gpui Input 上键盘焦点并按需唤起
    /// padnav 的手柄 text 键盘模块；已聚焦再确认 = 宿主收回焦点。
    /// 文本回投仍走 Input 的 Change 事件（与鼠标路径同源），不经导航。
    Input,
    /// dock 自身部件（收起/重开/tab）——宿主调 dock 的 apply_action，
    /// 不走插件 ui_event 钩子。
    Dock(DockAction),
}

/// 聚焦指示：accent 描边 + 半透明 accent 底纹，absolute overlay 画在控件
/// bounds 内的最上层。不用外扩环——负 margin 环会伸进相邻控件下方，
/// 被后绘制的兄弟节点盖住（实测：环只剩缝隙里一条，几乎不可见）。
/// 底纹 alpha 与圆角走 Theme（focus_ring / radius）。
pub(crate) fn focus_overlay(el: gpui_kit::AnyElement, theme: &Theme) -> gpui_kit::AnyElement {
    div()
        .relative()
        .child(el)
        .child(
            div()
                .absolute()
                .inset_0()
                .border_2()
                .border_color(rgb(theme.accent))
                .rounded(px(theme.radius))
                .bg(gpui_kit::rgba(theme.focus_bg())),
        )
        .into_any_element()
}

/// grid 的行切片：children 按列数切行（末行可能不满）。gpui/taffy 没有
/// 原生 grid 布局，渲染用「每行一个 hstack、行内子项 flex_1 等宽」模拟；
/// columns 解析层已钳 1..=12，这里对 0 再防御一次（chunk_by 零 panic）。
pub(crate) fn grid_rows(children: &[UiNode], columns: u32) -> Vec<&[UiNode]> {
    let step = columns.max(1) as usize;
    children.chunks(step).collect()
}

/// chip_row 的折叠切分（纯函数，可单测）：返回（可见 chips, 被折叠数）。
/// 未展开且超出 max_visible 时只留前 max_visible 个、其余并入 +N；展开态
/// 全量可见、折叠数为 0。max_visible 解析层已钳 1..=20，这里对 0 再防御
/// 一次（同 grid_rows 对 columns=0 的兜底，切分零 panic）。
pub(crate) fn chip_row_split(
    children: &[UiNode],
    max_visible: usize,
    expanded: bool,
) -> (Vec<&UiNode>, usize) {
    let limit = max_visible.max(1);
    if expanded || children.len() <= limit {
        return (children.iter().collect(), 0);
    }
    (children[..limit].iter().collect(), children.len() - limit)
}

/// 按名解析 gpui-kit 内置 Lucide 图标。脚本传 kebab-case（"chevron-left"），
/// 枚举变体是 PascalCase（ChevronLeft）——按 assets 构建脚本的变体命名
/// 规则（按 -/_ 切段、首字母大写）正推变体名再对 `IconName::ALL` 匹配，
/// 避免维护一份手抄映射表。非法名返回 None（图标是装饰性节点，渲染层
/// 空占位兜底，不报错不让面板渲染失败）。
pub(crate) fn resolve_icon(name: &str) -> Option<IconName> {
    let mut variant = String::with_capacity(name.len());
    for part in name.split(['-', '_']).filter(|p| !p.is_empty()) {
        let mut chars = part.chars();
        if let Some(first) = chars.next() {
            variant.push(first.to_ascii_uppercase());
            variant.push_str(&chars.as_str().to_ascii_lowercase());
        }
    }
    IconName::ALL
        .iter()
        .copied()
        .find(|i| format!("{i:?}") == variant)
}

/// x_* 节点的错误占位（面板内文本，不 crash 不 panic）。渲染期查注册表
/// 未命中 / 渲染器拒绝时由桥调用；纯渲染器路径（无注册表）统一按未注册
/// 处理——reason 用来区分两种文案，方便插件作者定位问题。
pub(crate) fn custom_placeholder(ty: &str, reason: &str, theme: &Theme) -> gpui_kit::AnyElement {
    // 元素 id 固定为 custom-{ty}：测试/宿主 devtools 可按 id 定位占位
    div()
        .id(SharedString::from(format!("custom-{ty}")))
        .w_full()
        .p(px(6.0))
        .border_1()
        .border_color(gpui_kit::rgba(theme.danger_rgba()))
        .rounded(px(theme.radius_md))
        .text_size(px(12.0))
        .text_color(rgb(theme.danger))
        .child(format!(
            "⚠ {ty} {reason}（宿主私有控件由宿主通过 set_node_renderer 注册）"
        ))
        .into_any_element()
}

/// 套上脚本声明的内边距；没声明就不设，布局与从前相同。
fn padded(el: gpui_kit::Div, padding: Option<UiSpacing>, theme: &Theme) -> gpui_kit::Div {
    match padding {
        Some(padding) => el.p(px(padding.px(theme.padding))),
        None => el,
    }
}

/// 套上脚本声明的外边距：用一层透明容器的 padding 来留，而不是 `.m()`。
/// 容器自己是撑满宽度的，再直接加 margin 就成了「100% 宽 + 两侧外边距」，
/// 右边溢出父容器。容器没有背景和描边，外包一层的观感和外边距相同。没声明
/// 就不包。
fn margined(el: gpui_kit::Div, margin: Option<UiSpacing>, theme: &Theme) -> gpui_kit::AnyElement {
    match margin {
        Some(margin) => div()
            .w_full()
            .p(px(margin.px(theme.margin)))
            .child(el)
            .into_any_element(),
        None => el.into_any_element(),
    }
}

/// 容器节点（VStack/HStack/List/Grid）的公共构建。render_node 与
/// bridge.render_controlled 两棵递归共用，`child` 闭包决定子节点递归
/// 入口（桥接层要拦 Input/Slider，纯渲染器直接递归自身）。闭包第二参
/// 为网格列数覆盖：Grid 传 `Some(columns)`（子树 2D 导航打标），其余
/// 容器传 `None`（继承祖先）。
pub(crate) fn build_container(
    node: &UiNode,
    children: &[UiNode],
    theme: &Theme,
    mut child: impl FnMut(&UiNode, Option<usize>) -> gpui_kit::AnyElement,
) -> gpui_kit::AnyElement {
    match node {
        UiNode::HStack {
            gap,
            align,
            justify,
            wrap,
            padding,
            margin,
            ..
        } => {
            // w_full：stack 根按容器宽拉伸——滚动容器里不约束宽度的
            // max-content 布局会横向溢出面板（拖拽 resize 场景必现）。
            // 交叉轴对齐（v1.4）缺省居中（历史行为）；主轴分布（v1.5）
            // 缺省 start（历史行为）。wrap → flex_wrap（自然宽 item）。
            let mut row = padded(
                div().flex().flex_row().gap(px(*gap)).w_full(),
                *padding,
                theme,
            );
            row = match align {
                Some(UiAlign::Start) => row.items_start(),
                Some(UiAlign::End) => row.items_end(),
                _ => row.items_center(),
            };
            row = match justify {
                Some(UiJustify::Center) => row.justify_center(),
                Some(UiJustify::End) => row.justify_end(),
                Some(UiJustify::Between) => row.justify_between(),
                _ => row,
            };
            if *wrap {
                row = row.flex_wrap();
            }
            for c in children {
                row = row.child(child(c, None));
            }
            margined(row, *margin, theme)
        }
        UiNode::VStack {
            gap,
            align,
            justify,
            padding,
            margin,
            ..
        } => {
            // 同上：交叉轴（水平）缺省拉伸；主轴（垂直）缺省 start。
            let mut col = padded(
                div().flex().flex_col().gap(px(*gap)).w_full(),
                *padding,
                theme,
            );
            col = match align {
                Some(UiAlign::Start) => col.items_start(),
                Some(UiAlign::Center) => col.items_center(),
                Some(UiAlign::End) => col.items_end(),
                None => col,
            };
            col = match justify {
                Some(UiJustify::Center) => col.justify_center(),
                Some(UiJustify::End) => col.justify_end(),
                Some(UiJustify::Between) => col.justify_between(),
                _ => col,
            };
            for c in children {
                col = col.child(child(c, None));
            }
            margined(col, *margin, theme)
        }
        UiNode::List { children } => {
            // 行距走 Theme.gap 档（原字面量 4.0）
            let mut stack = div().flex().flex_col().gap(px(theme.gap)).w_full();
            for c in children {
                stack = stack.child(child(c, None));
            }
            stack.into_any_element()
        }
        UiNode::Grid {
            columns,
            gap,
            children,
        } => {
            // 行切片模拟 grid：每行一个 hstack，行内子项各包一层 flex_1
            // 等分宽度（末行不满也按剩余数等分，视觉占满整行）。gap 缺省
            // 走 Theme.gap_lg 档（历史行为），显式 gap 覆盖（卡片墙留
            // 呼吸感用）。
            let g = px(gap.unwrap_or(theme.gap_lg));
            let mut col = div().flex().flex_col().gap(g).w_full();
            for row in grid_rows(children, *columns) {
                let mut row_el = div().flex().flex_row().gap(g).w_full();
                for c in row {
                    row_el = row_el.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(child(c, Some(*columns as usize))),
                    );
                }
                col = col.child(row_el);
            }
            col.into_any_element()
        }
        _ => unreachable!("build_container 只接受 VStack/HStack/List/Grid"),
    }
}

/// 纯节点渲染（无动态控件状态的）。input/slider 由桥接层处理。
/// `theme` 为运行期主题快照（桥每帧从共享引用读出），换主题下帧生效。
/// `nav_cols`：继承自祖先 Grid 的列数（最近 Grid 祖先优先），登记
/// NavItem 时随条目打标——方向键 2D 步进的几何来源。
pub fn render_node<V: UiEventTarget>(
    node: &UiNode,
    sink: &Sink<V>,
    theme: &Theme,
    nav: &mut NavRegistry<'_>,
    nav_cols: Option<usize>,
) -> gpui_kit::AnyElement {
    match node {
        UiNode::VStack { children, .. }
        | UiNode::HStack { children, .. }
        | UiNode::List { children }
        | UiNode::Grid { children, .. } => build_container(node, children, theme, |c, over| {
            render_node(c, sink, theme, nav, over.or(nav_cols))
        }),
        UiNode::Text {
            text,
            muted,
            strong,
            size,
            align,
            truncate,
        } => {
            let mut el = div().text_size(if *strong { px(15.0) } else { px(13.0) });
            if *strong {
                el = el.font_weight(gpui_kit::FontWeight::SEMIBOLD);
            }
            if let Some(s) = size {
                el = el
                    .text_size(px(*s))
                    .font_weight(gpui_kit::FontWeight::NORMAL);
            }
            // 水平对齐 + 单行截断（v1.5 布局属性）：text_left/center/right
            // 对齐行内文本；truncate = 单行省略号（长游戏名/路径），需要
            // 父链给得出有界宽度，超出即裁剪——语义同 CSS text-overflow。
            el = match align {
                Some(UiAlign::Center) => el.text_center(),
                Some(UiAlign::End) => el.text_right(),
                _ => el,
            };
            if *truncate {
                el = el.truncate();
            }
            // 字体注入点（roadmap §4.2）：宿主主题声明了 family 就让脚本
            // 文字用它（anyemu 像素字体惯例）。只注入 Text 节点——按钮等
            // gpui-kit 组件跟随宿主全局字体，不归插件主题管。
            if let Some(family) = &theme.font_family {
                el = el.font_family(family.clone());
            }
            el.text_color(rgb(if *muted { theme.text_muted } else { theme.text }))
                .child(text.clone())
                .into_any_element()
        }
        UiNode::Card { grow, children } => {
            // 圆角面板卡片：panel 底 + hairline 描边 + 内边距，悬停描边
            // 转强调色（原生悬停，插件无需处理事件）。grow → flex_1。
            // 内部 gap/padding（6/10）是组件几何不归主题（见 Theme::gap 注释）。
            // hover 色先取值再进闭包：hover 回调是 'static，不能借 &Theme。
            let hover_border = rgb(theme.accent);
            let mut card = div()
                .flex()
                .flex_col()
                .gap(px(6.0))
                .p(px(10.0))
                .bg(gpui_kit::rgba(theme.panel_rgba()))
                .border_1()
                .border_color(rgb(theme.hairline))
                .rounded(px(theme.radius))
                .overflow_hidden()
                .hover(move |s| s.border_color(hover_border))
                .w_full();
            if *grow {
                card = card.flex_1().min_w_0();
            }
            for c in children {
                card = card.child(render_node(c, sink, theme, nav, nav_cols));
            }
            card.into_any_element()
        }
        UiNode::Chip { text, tone } => {
            let accent = tone == "accent";
            let mut chip = div()
                .flex()
                .px(px(6.0))
                .py(px(2.0))
                .rounded(px(theme.radius_sm))
                .text_size(px(10.0))
                .text_color(rgb(if accent {
                    theme.accent
                } else {
                    theme.text_muted
                }))
                .bg(gpui_kit::rgba(theme.chip_bg_rgba(accent)))
                .child(text.clone());
            if accent {
                chip = chip.font_weight(gpui_kit::FontWeight::MEDIUM);
            }
            chip.into_any_element()
        }
        UiNode::ChipRow { children, .. } => {
            // 纯渲染器没有展开态存储（在桥里，键 `chiprow:{panel}:{id}`），
            // 不折叠、全量渲染：纯路径只服务测试/降级，宿主正常走桥的折叠
            // 路径（render::chip_row_split + 本地展开 Cell）。
            let mut row = div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(theme.gap))
                .w_full();
            for c in children {
                row = row.child(render_node(c, sink, theme, nav, nav_cols));
            }
            row.into_any_element()
        }
        UiNode::Button {
            id,
            label,
            kind,
            disabled,
            opens_modal,
            data,
        } => {
            use gpui_kit::base::Disableable;
            let focused =
                nav.register_with(&sink.panel, id, NavActivate::Click, data.clone(), nav_cols);
            let sink = sink.clone();
            let ctl = id.clone();
            // opens_modal 的按钮点击 → OpenModal 事件（宿主拦截开弹窗）
            let emit_kind = match opens_modal {
                Some(m) => UiEventKind::OpenModal(m.clone()),
                None => UiEventKind::Click,
            };
            // data 随点击原样回投（emit_with_data 只在 Some 时进 payload）
            let data = data.clone();
            let mut b = Button::new(SharedString::from(format!("btn-{}", id)))
                .label(label.clone())
                .disabled(*disabled)
                .on_click(move |_: &ClickEvent, _window, cx| {
                    sink.emit_with_data(ctl.clone(), emit_kind.clone(), data.clone(), cx);
                });
            match kind {
                ButtonKind::Primary => b = b.primary(),
                ButtonKind::Danger => b = b.danger(),
                ButtonKind::Default => {}
            }
            let el = b.into_any_element();
            if focused {
                focus_overlay(el, theme)
            } else {
                el
            }
        }
        UiNode::Toggle { id, label, checked } => {
            let sink = sink.clone();
            let ctl = id.clone();
            let focused = nav.register(&sink.panel, id, NavActivate::Toggle(*checked), nav_cols);
            let mut sw = Switch::new(SharedString::from(format!("sw-{}", id)))
                .checked(*checked)
                .on_click(move |checked: &bool, _window, cx| {
                    sink.emit(ctl.clone(), UiEventKind::Toggle(*checked), cx);
                });
            if let Some(l) = label {
                sw = sw.label(SharedString::from(l.clone()));
            }
            let el = sw.into_any_element();
            if focused {
                focus_overlay(el, theme)
            } else {
                el
            }
        }
        UiNode::Select {
            id,
            options,
            selected,
        } => {
            // 分段按钮组：小选项集够用且手柄导航友好；大选项集用 P2 的 modal。
            // 整组注册为一个导航项：确认切下一选项（环绕）。options 存
            // (value, label)：显示 label、事件回投 value——脚本层的存储键
            // 与界面文案解耦（字符串数组旧形态下两者相等，语义不变）。
            let focused = !options.is_empty()
                && nav.register(
                    &sink.panel,
                    id,
                    NavActivate::Select {
                        options: options.clone(),
                        current: selected.clone(),
                    },
                    nav_cols,
                );
            // 分段按钮 gap 走 Theme.gap 档（原字面量 4.0）
            let mut row = div().flex().flex_row().flex_wrap().gap(px(theme.gap));
            for (value, label) in options {
                let sink = sink.clone();
                let ctl = id.clone();
                let value = value.clone();
                let label = label.clone();
                let is_sel = selected.as_deref() == Some(value.as_str());
                let mut b = Button::new(SharedString::from(format!("sel-{}-{value}", id)))
                    .label(label)
                    .on_click(move |_: &ClickEvent, _window, cx| {
                        sink.emit(ctl.clone(), UiEventKind::Change(value.clone()), cx);
                    });
                if is_sel {
                    b = b.primary();
                }
                row = row.child(b);
            }
            if focused {
                focus_overlay(row.into_any_element(), theme)
            } else {
                row.into_any_element()
            }
        }
        UiNode::Input { .. }
        | UiNode::Slider { .. }
        | UiNode::Scroll { .. }
        | UiNode::Tabs { .. }
        | UiNode::TextArea { .. } => {
            // 由桥接层（持有实体/订阅/滚动句柄/激活态 Cell）处理；渲染器
            // 单独遇到时兜底：scroll 降级为普通容器（无滚动能力但不至于
            // 空缺）。tabs/text_area 无桥无法降级（激活态与文本实体都存
            // 在桥里），与 input/slider 同样画「动态控件」占位。
            if let UiNode::Scroll { children, .. } = node {
                // 降级堆叠 gap 走 Theme.gap_lg 档（原字面量 8.0）
                let mut stack = div().flex().flex_col().gap(px(theme.gap_lg)).w_full();
                for c in children {
                    stack = stack.child(render_node(c, sink, theme, nav, nav_cols));
                }
                return stack.into_any_element();
            }
            div()
                .text_size(px(12.0))
                .text_color(rgb(theme.text_muted))
                .child("（动态控件）")
                .into_any_element()
        }
        UiNode::Image {
            path,
            max_width,
            max_height,
            fill,
            object_fit,
        } => {
            // 路径是否允许该插件显示由 UiBridge 在渲染前校验（空的 path
            // 就是被拒的）；绕过桥直接调本函数等于跳过校验。
            let p = PathBuf::from(path);
            if !p.is_file() {
                return div()
                    .text_size(px(12.0))
                    .text_color(rgb(theme.text_muted))
                    .child("（图片不可用）")
                    .into_any_element();
            }
            // 固定声明框 + object_fit，而不是裸 img 的 max_w/max_h：
            // gpui img 会请求内联尺寸并附带 aspect_ratio，taffy 的 max
            // 约束在非整比大图上（如 Picotron 480×270 缩略图）算出的
            // 布局会超过声明上限，把卡片网格挤爆、溢出滚动内容。
            // 固定框让布局绝不越界。fill=true → 宽度吃满容器（磁贴宽）、
            // 高度固定 max_height，配 object_fit="cover" 裁切对齐——
            // CSS `object-fit: cover; width: 100%` 的等价物。
            let fit = match object_fit {
                Some(UiObjectFit::Cover) => gpui_kit::ObjectFit::Cover,
                Some(UiObjectFit::Contain) => gpui_kit::ObjectFit::Contain,
                Some(UiObjectFit::Fill) => gpui_kit::ObjectFit::Fill,
                Some(UiObjectFit::ScaleDown) | None => gpui_kit::ObjectFit::ScaleDown,
            };
            let mut frame = if *fill {
                div().w_full().h(px(*max_height))
            } else {
                div().w(px(*max_width)).h(px(*max_height))
            };
            frame = frame
                .overflow_hidden()
                .child(img(p).size_full().object_fit(fit));
            frame.into_any_element()
        }
        UiNode::Progress {
            value,
            min,
            max,
            label,
        } => {
            // 填充比例 0..1（max<=min 恒 0），用 relative 宽度铺在轨道上
            let ratio = if max > min {
                ((value - min) / (max - min)).clamp(0.0, 1.0)
            } else {
                0.0
            };
            let mut col = div().flex().flex_col().gap(px(4.0)).w_full();
            if let Some(l) = label {
                col = col.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(theme.text_muted))
                        .child(l.clone()),
                );
            }
            col = col.child(
                // 轨道底色走弱化发丝线；圆角 3.0 留字面量——轨道高 6px 的
                // 半高胶囊，属组件几何（跟随高度而非主题档位）
                div()
                    .h(px(6.0))
                    .w_full()
                    .rounded(px(3.0))
                    .bg(gpui_kit::rgba(theme.hairline_rgba()))
                    .child(
                        div()
                            .h_full()
                            .w(gpui_kit::relative(ratio as f32))
                            .rounded(px(3.0))
                            .bg(rgb(theme.accent)),
                    ),
            );
            col.into_any_element()
        }
        UiNode::Item {
            id,
            data,
            fit,
            children,
        } => {
            // 可点击条目：整行 hover 高亮 + click 回投 Click（data 原样
            // 带回，emit_with_data）。进导航表（register_with 带 data），
            // 手柄 confirm 走与鼠标点击同一命令路径、同载荷。
            let focused =
                nav.register_with(&sink.panel, id, NavActivate::Click, data.clone(), nav_cols);
            let child_sink = sink.clone();
            let emit_sink = sink.clone();
            let ctl = id.clone();
            let data = data.clone();
            // hover 色先取值再进闭包（'static 回调不能借 &Theme，同 Card）
            let hover_bg = gpui_kit::rgba(theme.hairline_rgba());
            let mut row = div()
                .id(SharedString::from(format!("item-{id}")))
                // debug_selector：debug + test-support 构建下可按
                // "ui-item-{id}" 从 VisualTestContext::debug_bounds 取框
                // （测试/宿主 devtools 定位用；release 是 no-op）
                .debug_selector(move || format!("ui-item-{id}"))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .p(px(6.0))
                .rounded(px(theme.radius_md))
                .cursor_pointer()
                .hover(move |s| s.bg(hover_bg))
                .on_click(move |_: &ClickEvent, _window, cx| {
                    emit_sink.emit_with_data(ctl.clone(), UiEventKind::Click, data.clone(), cx);
                });
            // 缺省拉伸（历史行为：整行 hover / 列表行语义）；fit=true →
            // 自然宽（内容撑开，chips 行 / 居中翻页行用）。
            if !*fit {
                row = row.w_full();
            }
            for c in children {
                row = row.child(render_node(c, &child_sink, theme, nav, nav_cols));
            }
            let el = row.into_any_element();
            if focused {
                // 聚焦条目捕获绘制 bounds（窗口绝对坐标）：宿主滚动跟随
                // 的几何来源——插件树卡片随手柄光标滚进视口（anyemu
                // PluginCenter::follow_libview_focus 比较视口调 offset）。
                // 无槽位（纯渲染器/测试路径）时只画焦点环。
                match nav.focused_bounds.clone() {
                    Some(slot) => {
                        let panel = sink.panel.clone();
                        let ctl = id.clone();
                        div()
                            .on_children_prepainted(move |children, _, _| {
                                if let Some(b) = children.first() {
                                    tracing::debug!(
                                        "[scroll-follow] capture panel={} ctl={} y={}..={} h={}",
                                        panel,
                                        ctl,
                                        b.origin.y,
                                        b.bottom(),
                                        b.size.height
                                    );
                                    *slot.borrow_mut() = Some((panel.clone(), ctl.clone(), *b));
                                }
                            })
                            .child(focus_overlay(el, theme))
                            .into_any_element()
                    }
                    None => focus_overlay(el, theme),
                }
            } else {
                el
            }
        }
        UiNode::Icon { name, size } => {
            // 装饰性节点：svg 的 text_color 必须直接放 svg 上（继承色画不
            // 出内容，见 dock.rs 注释）；非法名渲染同尺寸空占位不报错。
            match resolve_icon(name) {
                Some(icon) => svg()
                    .path(icon.path())
                    .size(px(*size))
                    .flex_shrink_0()
                    .text_color(rgb(theme.text_muted))
                    .into_any_element(),
                None => div().size(px(*size)).into_any_element(),
            }
        }
        UiNode::Custom { ty, .. } => {
            // 纯渲染器没有宿主注册表（注册表在桥里，见 bridge.rs）——只能
            // 按未注册画占位。占位走这条纯路径可单测，不必起 gpui 窗口。
            // 真正的注册表分流在 bridge.render_controlled。
            custom_placeholder(ty, "未在宿主注册", theme)
        }
        UiNode::Spacer { size } => {
            let mut el = div();
            el = match size {
                Some(s) => el.h(px(*s)),
                None => el.flex_1(),
            };
            el.into_any_element()
        }
        UiNode::Divider => div()
            .h(px(1.0))
            .w_full()
            .bg(gpui_kit::rgba(theme.hairline_rgba()))
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grid_rows_slice_by_columns() {
        let kids: Vec<UiNode> = (0..5)
            .map(|i| UiNode::Text {
                text: i.to_string(),
                muted: false,
                strong: false,
                size: None,
                align: None,
                truncate: false,
            })
            .collect();
        // 3 列 5 项 → 2 行（3+2，末行不满）
        let rows = grid_rows(&kids, 3);
        assert_eq!(rows.iter().map(|r| r.len()).collect::<Vec<_>>(), [3, 2]);
        // 恰好整除 → 无空行
        let rows = grid_rows(&kids, 5);
        assert_eq!(rows.len(), 1);
        // 空网格 → 无行
        assert!(grid_rows(&[], 4).is_empty());
        // 防御：columns=0 不 panic（解析层已钳，这里是最后一道）
        let rows = grid_rows(&kids, 0);
        assert_eq!(
            rows.iter().map(|r| r.len()).collect::<Vec<_>>(),
            [1, 1, 1, 1, 1]
        );
    }

    #[test]
    fn chip_row_split_folds_overflow_and_expands_fully() {
        let chip = |t: &str| UiNode::Chip {
            text: t.to_string(),
            tone: "muted".into(),
        };
        let kids: Vec<UiNode> = (0..5).map(|i| chip(&i.to_string())).collect();
        // 折叠：max_visible=2 → 前 2 可见、3 个并入 +N
        let (visible, hidden) = chip_row_split(&kids, 2, false);
        assert_eq!(visible.len(), 2);
        assert_eq!(hidden, 3);
        // 未超 max_visible：不折叠、+N 不出现（hidden=0 时桥不画 +N chip）
        let (visible, hidden) = chip_row_split(&kids, 5, false);
        assert_eq!(visible.len(), 5);
        assert_eq!(hidden, 0);
        // 展开态：全量可见、折叠数清零
        let (visible, hidden) = chip_row_split(&kids, 2, true);
        assert_eq!(visible.len(), 5);
        assert_eq!(hidden, 0);
        // 防御：max_visible=0 不 panic（解析层已钳 1..=20，这里是最后一道）
        let (visible, hidden) = chip_row_split(&kids, 0, false);
        assert_eq!(visible.len(), 1);
        assert_eq!(hidden, 4);
        // 空容器：无可见无折叠
        let (visible, hidden) = chip_row_split(&[], 3, false);
        assert!(visible.is_empty() && hidden == 0);
    }

    #[test]
    fn icon_name_resolution_matches_lucide_set() {
        // kebab-case 全名命中（gpui-kit 内置 Lucide 集里确实存在的图标）
        assert_eq!(resolve_icon("chevron-left"), Some(IconName::ChevronLeft));
        assert_eq!(resolve_icon("play"), Some(IconName::Play));
        assert_eq!(resolve_icon("gamepad-2"), Some(IconName::Gamepad2));
        assert_eq!(resolve_icon("sparkles"), Some(IconName::Sparkles));
        // snake_case 同样容忍
        assert_eq!(resolve_icon("chevron_right"), Some(IconName::ChevronRight));
        // 非法名 → None（渲染层空占位兜底，不报错）
        assert_eq!(resolve_icon("not-a-real-icon"), None);
        assert_eq!(resolve_icon(""), None);
    }

    #[test]
    fn custom_placeholder_message_mentions_unregistered() {
        // 占位文案给插件作者两条线索：控件名 + 注册途径
        // 只验证不 panic 且文案可构造（元素内容不可反查，文案拼装逻辑
        // 在调用点，集成测试里用快照再查）
        let _ = custom_placeholder("x_missing", "未在宿主注册", &Theme::default());
    }
}
