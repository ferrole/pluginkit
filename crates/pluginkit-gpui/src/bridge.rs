//! UiBridge：PluginHost + gpui 动态控件状态（Input/Slider 实体、滚动句柄）
//! + 面板渲染入口。宿主视图持有它并实现 [`UiEventTarget`] 完成事件回环。

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::{Arc, RwLock};

use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarAxis};
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::{
    App, AppContext, ClickEvent, Context, Entity, FontWeight, InteractiveElement, IntoElement,
    KeyBinding, ParentElement, ScrollHandle, SharedString, StatefulInteractiveElement, Styled,
    Window, div, px, rgb,
};
use pluginkit::{PanelEntry, PluginError, PluginHost};

use crate::render::{NodeCtx, NodeRenderer, Sink, UiEventTarget, render_node};
use crate::theme::Theme;
use crate::tree::UiEvent;
use crate::tree::{UiEventKind, UiNode, has_images, map_images, parse_tree};

/// 单面板渲染错误（进宿主 UI 的错误占位）。
#[derive(Debug, Clone)]
pub struct PanelError {
    pub plugin_id: String,
    pub panel_id: String,
    pub error: String,
}

/// 单独重绘的界面在导航表里的先后：按所在区域。
fn zone_rank(zone: Option<&str>) -> u8 {
    match zone {
        Some("left") => 0,
        Some("right") => 2,
        Some("bottom") => 3,
        _ => 1,
    }
}

/// 已建过订阅的控件标记：(kind, plugin_id, control_id)。
type SubKey = (String, String, String);

/// 宿主注册的 modal 开启确认：返回 false 拒绝打开。缺省（未注册）语义 =
/// modal 存在且未打开即允许（与历史宿主行为一致）。
pub type ModalOpener = Box<dyn Fn(&str) -> bool>;

/// 宿主注册的 modal 关闭通知（宿主侧收尾用，如停音频）。注意：桥在宿主
/// 视图的 update 上下文内被调，闭包里不得再 `entity.update` 同一视图
/// （gpui 会因重复可变借用 panic）——需要改视图状态请让闭包只投递消息，
/// 由宿主的轮询循环消费。
pub type ModalCloser = Box<dyn Fn(&str)>;

/// [`UiBridge::render_scrolled_fn`] / 内部 [`UiBridge::render_scrolled_tree`]
/// 的取树定位：插件 id、要调的函数、入参、面板 id 与滚动命名空间 kind。
/// 收拢成 struct 是为参数表瘦身（原散参加 args 后超 clippy 的 7 参上限，
/// 同 RenderCx 先例），modal/page 调用点也共享同一组定位字段。
pub struct ScrolledFn<'a> {
    pub plugin_id: &'a str,
    /// 要调用的插件函数名（modal/page 的 open_fn、视图的 render_fn）。
    pub fn_name: &'a str,
    /// 该函数的入参（modal/page 无参传 `&[]`）。
    pub args: &'a [serde_json::Value],
    /// 面板 id（事件 sink 的 panel、滚动句柄键的一部分）。
    pub id: &'a str,
    /// 渲染种类前缀（"modal" / "page" / 宿主自选如 "libview"），参与
    /// 滚动句柄与元素 id 命名空间。
    pub kind: &'static str,
}

/// [`UiBridge::render_controlled`] 递归不变量：插件 id / 停靠区 / 主题
/// 快照 / 事件回投句柄。收拢成 struct 是为参数表瘦身——递归每层只传一
/// 个 Copy 值（原散参形态加 theme 后已超 clippy 的 7 参上限）。
struct RenderCx<'a, V: UiEventTarget> {
    plugin_id: &'a str,
    zone: Option<&'static str>,
    sink: &'a Sink<V>,
    theme: &'a Theme,
    /// 继承自祖先 Grid 的列数（最近 Grid 祖先优先）：Grid 分支对子树
    /// 覆盖，登记 NavItem 时随条目打标（方向键 2D 步进的几何来源）。
    nav_cols: Option<usize>,
}

// 手写 Clone/Copy：字段全是共享引用（Copy 与 V 无关），derive 会画蛇
// 添足加 `V: Clone` 约束，把调用点的 Sink<V> 泛型卡死。
impl<V: UiEventTarget> Clone for RenderCx<'_, V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V: UiEventTarget> Copy for RenderCx<'_, V> {}

/// 聚焦条目绘制 bounds 的捕获槽类型（桥 ↔ 渲染注册表共享）：
/// (panel, control, 窗口绝对坐标 bounds)——control 供宿主校验 bounds
/// 属于哪个焦点（焦点变化帧槽里还是旧卡片的，新卡片的要等下一帧）。
pub type FocusedBoundsSlot =
    std::rc::Rc<std::cell::RefCell<Option<(String, String, gpui_kit::Bounds<gpui_kit::Pixels>)>>>;

pub struct UiBridge {
    pub host: PluginHost,
    /// 运行期主题（roadmap §4.2）：共享引用 + 内部可变——宿主换主题走
    /// [`UiBridge::set_theme`]，下帧渲染生效，不重建桥（桥被宿主视图
    /// 持有，重建意味着丢掉控件实体/滚动位置/订阅）。渲染入口读快照
    /// （[`UiBridge::theme`]），持有锁的时间 = 一次 clone，不跨渲染帧。
    /// std RwLock 的中毒风险用 into_inner 兜底：gpui 单线程使用下不存
    /// 在写线程 panic 的并发场景，中毒（理论可能）也绝不 wedge 渲染。
    theme: Arc<RwLock<Theme>>,
    /// 宿主私有控件（x_*）渲染器注册表（roadmap §4.1）：ty 全名 → 渲染器。
    /// 宿主启动时注册；装卸插件不影响注册表（渲染器归宿主不归插件）。
    node_renderers: HashMap<String, NodeRenderer>,
    /// 已打开的插件 modal 栈（宿主视图原来各自维护——事件泵内建后收归
    /// 桥，dispatch_standard 才能在无视图借用的情况下拦 OpenModal/__close）。
    modal_stack: Vec<String>,
    modal_opener: Option<ModalOpener>,
    modal_closer: Option<ModalCloser>,
    /// 渲染调用的墙钟时间片（`set_render_timeout`）。None = 用
    /// `SandboxPolicy::call_timeout`。渲染跑在帧里，宿主通常想给它比命令、
    /// 任务回调短得多的预算。
    render_timeout: Option<std::time::Duration>,
    /// 已渲染界面（面板/modal/页面）的归属：界面 id → 插件 id。`ui_event`
    /// 按它定向投递给归属插件的钩子，别的插件收不到。
    surface_owners: HashMap<String, String>,
    /// 已经告警过的渲染期拒绝（图片路径、私有控件权限），每条只报一次：
    /// 渲染每帧都跑，不去重会把插件日志刷满。
    noticed: HashSet<String>,
    /// (plugin_id, control_id) → Input 实体。惰性创建；初始值以脚本树首次为准。
    inputs: HashMap<(String, String), Entity<InputState>>,
    /// (plugin_id, control_id) → 上一帧树里的 input value。用于区分「脚本改了
    /// 树值」（要推进实体）和「用户打字只改了实体」（树值没动，不能推——
    /// 否则打字会被旧树值冲掉）。slider 靠拖拽瞬时性没这个问题，input 必须
    /// 显式记录。
    input_tree_values: HashMap<(String, String), String>,
    /// (plugin_id, control_id) → Slider 实体。
    sliders: HashMap<(String, String), Entity<SliderState>>,
    /// (plugin_id, control_id) → Textarea 实体（描述树 v1.3 多行输入）。
    /// 生命周期/双写防冲同 inputs（见上）。
    textareas: HashMap<(String, String), Entity<TextareaState>>,
    /// (plugin_id, control_id) → 上一帧树里的 text_area value。同
    /// input_tree_values：区分「脚本改树值」与「用户打字只改实体」。
    textarea_tree_values: HashMap<(String, String), String>,
    /// tabs 激活态（描述树 v1.3）：`tabs:{panel}:{id}` → Rc<Cell<usize>>。
    /// Rc<Cell> 是刻意的——tab 头点击闭包是 'static，拿不到 &mut bridge，
    /// 捕获 Rc 直改再 notify（同 dock 的 Cell 惯例）。树里的 active 只作
    /// entry 首次初值，实体已有则以实体为准。
    tabs_active: HashMap<String, Rc<Cell<usize>>>,
    /// chip_row 展开态（描述树 v1.3）：`chiprow:{panel}:{id}` → Rc<Cell<bool>>。
    /// 纯本地视图态（不回投 ui_event），+N/收起点击闭包直改 + notify。
    /// 注：键按 panel 不带 plugin_id（跨插件同名面板的此状态会互串——
    /// 只是一个 bool/usize 的视图态，无数据风险），装卸插件不清理（残留
    /// 两个小 Cell 无害，同 id 重装还能续上展开态）。
    chiprow_expanded: HashMap<String, Rc<Cell<bool>>>,
    /// panel_id → 整面板滚动句柄（跨渲染保持滚动位置）。
    scrolls: HashMap<String, ScrollHandle>,
    /// Input/Slider 事件订阅，按控件键保活（drop 即退订；同时兼作
    /// 「已订阅」去重表——entry 缺席 = 未订阅）。插件卸载时随条目一并
    /// drop：订阅闭包持有旧控件实体的强引用，留在 Vec 里会泄漏实体。
    subs: HashMap<SubKey, gpui_kit::Subscription>,
    /// 最近一次渲染的面板错误（按面板覆盖；渲染成功即清除）。
    errors: HashMap<String, PanelError>,
    /// 插件菜单项快捷键表（roadmap §4.6）：path → keystroke 串（如
    /// "cmd-shift-c"）。为什么放 gpui 侧而不是 pluginkit：register_menu
    /// 归 pluginkit crate，键位是宿主（gpui）概念且必须与宿主 keymap
    /// 查重——宿主启动后按 path 配键（opt-in），桥在绑定前统一查冲突。
    menu_keys: HashMap<String, String>,
    /// 已成功挂进 keymap 的 path 集（幂等：rebuild_menus 每次装卸插件
    /// 都会跑，重复 bind 会让 keymap 里堆重复绑定）。键位变更 = 宿主先
    /// 重新 set_menu_keybinding（同 path 覆盖会重置此标记，见方法注释）。
    menu_keys_bound: std::collections::HashSet<String>,
    /// 手柄/键盘导航登记表：渲染期按视觉顺序重建（render_docked 结尾
    /// 从 nav_sink 发布）。宿主据它建光标表——confirm 走 on_ui_event /
    /// dock apply_action，与鼠标点击同一命令路径（padnav 惯例）。
    pub nav_items: Vec<crate::render::NavItem>,
    /// 渲染期收集缓冲（RefCell：dock 部件与树控件交错登记，避开借用
    /// 冲突）；render_docked 结尾 take 进 nav_items。Rc 是为了单独重绘的
    /// 界面能临时换上自己的表（[`UiBridge::render_surface`]），换的时候
    /// 登记路径不用分叉。
    pub(crate) nav_sink: Rc<std::cell::RefCell<Vec<crate::render::NavItem>>>,
    /// 单独重绘的界面（portal 里的插件面板等）的导航表：界面 → 它最近一帧
    /// 登记的条目。这些界面不在宿主的帧里，条目由界面自己交进来。
    surface_nav: Vec<(String, Vec<crate::render::NavItem>)>,
    /// `nav_items` 末尾有几条来自上面的界面表（重算时先截掉）。
    surface_nav_len: usize,
    /// 单独重绘的界面的条目此刻在不在 `nav_items` 里（[`UiBridge::hide_surfaces`]）。
    surfaces_shown: bool,
    /// 本帧聚焦条目的绘制 bounds（窗口绝对坐标）：聚焦元素渲染期用
    /// on_children_prepainted 捕获（(panel, bounds)），宿主拿它与自己的
    /// 滚动视口比较、越界调 offset——插件树滚动跟随（内容跟手柄光标）
    /// 的几何来源。Rc<RefCell> 刻意（'static 闭包捕获，同 dock Cell 惯例）。
    focused_item_bounds: FocusedBoundsSlot,
    /// 宿主设置的聚焦控件（渲染期给它画 accent 描边环）。在 render_docked
    /// 之前用上一帧 nav_items 算好（一帧滞后，列表稳定时无感）。
    pub nav_focus: Option<(String, String)>,
}

impl UiBridge {
    pub fn new(host: PluginHost, theme: Theme) -> Self {
        Self {
            host,
            theme: Arc::new(RwLock::new(theme)),
            node_renderers: HashMap::new(),
            modal_stack: Vec::new(),
            modal_opener: None,
            modal_closer: None,
            render_timeout: None,
            surface_owners: HashMap::new(),
            noticed: HashSet::new(),
            inputs: HashMap::new(),
            input_tree_values: HashMap::new(),
            sliders: HashMap::new(),
            textareas: HashMap::new(),
            textarea_tree_values: HashMap::new(),
            tabs_active: HashMap::new(),
            chiprow_expanded: HashMap::new(),
            scrolls: HashMap::new(),
            subs: HashMap::new(),
            errors: HashMap::new(),
            nav_items: Vec::new(),
            nav_sink: Rc::new(std::cell::RefCell::new(Vec::new())),
            surface_nav: Vec::new(),
            surface_nav_len: 0,
            surfaces_shown: true,
            focused_item_bounds: std::rc::Rc::new(std::cell::RefCell::new(None)),
            nav_focus: None,
            menu_keys: HashMap::new(),
            menu_keys_bound: std::collections::HashSet::new(),
        }
    }

    /// 注册宿主私有控件渲染器（roadmap §4.1）。ty 为节点 type 全名
    /// （约定 x_ 前缀命名空间，如 "x_emu_screen"）。渲染 `UiNode::Custom`
    /// 时查此表：命中交给闭包；未命中面板内画错误占位（不 crash）。
    pub fn set_node_renderer(&mut self, ty: &str, r: NodeRenderer) {
        self.node_renderers.insert(ty.to_string(), r);
    }

    /// 给插件菜单项配快捷键（roadmap §4.6，宿主 opt-in）。`path` 与插件
    /// `register_menu` 的 path 一致（如 "工具/清理"）；`key` 是 gpui
    /// keystroke 串（如 "cmd-shift-c"）。
    ///
    /// 实际挂键分两步：宿主在 `set_menus` **之前**调 [`Self::bind_menu_keys`]
    /// ——macOS 原生菜单的快捷键展示读的是 keymap，先绑键菜单才会显示
    /// ⌘⇧C。冲突（keystroke 已被宿主/其他插件占用）在 bind 阶段检测，
    /// log_warn 并跳过（不挂），菜单点击路径不受影响。
    pub fn set_menu_keybinding(&mut self, path: &str, key: &str) {
        if self.menu_keys.get(path).is_some_and(|k| k == key) {
            return; // 同键重设：无需重置幂等标记
        }
        self.menu_keys.insert(path.to_string(), key.to_string());
        // path 键位有变化（或首次配置）：允许重新走一遍冲突检测/绑定
        self.menu_keys_bound.remove(path);
    }

    /// 把 [`Self::set_menu_keybinding`] 配好的键挂进 keymap（宿主在每次
    /// rebuild_menus 的 `cx.set_menus` 之前调用）。返回本次实际挂上的
    /// path 列表（宿主可用来打日志/测试断言）。
    ///
    /// 跳过项（均 tracing::warn，不中断其余键位）：
    /// 1. path 未注册（插件被卸载/未声明 menu）；
    /// 2. keystroke 解析失败（拼错）；
    /// 3. 冲突：keystroke 已在 keymap（宿主键位或本批先挂的插件键位），
    ///    表内同键多条 path 由 [`crate::menu::dedupe_menu_keys`] 先到先得。
    pub fn bind_menu_keys(&mut self, cx: &mut App) -> Vec<String> {
        if self.menu_keys.is_empty() {
            return Vec::new();
        }
        // 幂等 + 表内查重（纯函数，可单测）：过滤掉已挂过/同键重复的条目
        let wanted: Vec<(String, String)> = self
            .menu_keys
            .iter()
            .filter(|(p, _)| !self.menu_keys_bound.contains(*p))
            .map(|(p, k)| (p.clone(), k.clone()))
            .collect();
        let (wanted, _dups) = crate::menu::dedupe_menu_keys(wanted);
        let mut bound = Vec::new();
        // path → action 现查注册表（装卸即时生效）
        let items = crate::menu::menu_items(&self.host);
        for (path, key) in wanted {
            let Some(action) = items
                .iter()
                .find(|(p, _)| *p == path)
                .map(|(_, a)| a.clone())
            else {
                tracing::warn!(path = %path, key = %key, "插件菜单键位跳过：path 未注册（插件卸载或未声明 menu）");
                continue;
            };
            // 动态 keystroke 串走 parse_with_os（parse 只收 &'static str）
            let Ok(keystroke) = gpui_kit::Keystroke::parse_with_os(&key, cx.platform_info().os)
            else {
                tracing::warn!(path = %path, key = %key, "插件菜单键位跳过：keystroke 解析失败");
                continue;
            };
            // 与宿主/其他插件既有键位查重：keymap 里该 keystroke 已有绑定
            // 即冲突，不覆盖（宿主键位优先，插件侧静默降级为菜单点击）。
            let clash = cx.all_bindings_for_input(std::slice::from_ref(&keystroke));
            if let Some(owner) = clash.first().map(|b| b.action().name()) {
                tracing::warn!(
                    path = %path,
                    key = %key,
                    owner = owner,
                    "插件菜单键位跳过：与既有键位冲突"
                );
                continue;
            }
            // KeyBinding::new 只收 &'static str，动态串必须走 load；
            // use_key_equivalents 与宿主 KeyBinding::new 一致取 false。
            match KeyBinding::load(&key, Box::new(action), None, false, None, cx) {
                Ok(binding) => {
                    cx.bind_keys([binding]);
                    self.menu_keys_bound.insert(path.clone());
                    bound.push(path);
                }
                Err(e) => {
                    tracing::warn!(path = %path, key = %key, error = %e, "插件菜单键位跳过：绑定失败");
                }
            }
        }
        bound
    }

    /// 换主题（roadmap §4.2）：写入共享引用，下一帧渲染生效。`&self`
    /// 是刻意的——宿主在只有共享借用的上下文（如别的持有者经 Arc）也
    /// 能切主题，无需等桥的可变借用。
    pub fn set_theme(&self, theme: Theme) {
        *self.theme.write().unwrap_or_else(|e| e.into_inner()) = theme;
    }

    /// 读主题快照（clone 一份；渲染入口各取一次，渲染期间用局部引用
    /// 传递，不再碰锁）。中毒时取内部值继续——锁中毒只说明某次写时
    /// panic，主题数据本身仍是上个完整值。
    pub fn theme(&self) -> Theme {
        self.theme.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// 给渲染调用（面板、modal、页面、带参渲染口）单独的墙钟时间片。
    /// `None` 用回 `SandboxPolicy::call_timeout`。超时的渲染函数照常进
    /// 插件日志并计入熔断。
    pub fn set_render_timeout(&mut self, timeout: Option<std::time::Duration>) {
        self.render_timeout = timeout;
    }

    /// 本次渲染调用用的时间片：桥单独设的，没设就是策略的。
    fn render_budget(&self) -> Option<std::time::Duration> {
        self.render_timeout.or(self.host.call_timeout())
    }

    /// 注册 modal 开启确认闭包（缺省：modal 存在且未打开即允许）。
    pub fn set_modal_opener(&mut self, opener: ModalOpener) {
        self.modal_opener = Some(opener);
    }

    /// 注册 modal 关闭通知闭包（含 `__close`/esc/backdrop/宿主主动关闭）。
    pub fn set_modal_closer(&mut self, closer: ModalCloser) {
        self.modal_closer = Some(closer);
    }

    /// 当前打开的 modal 栈（内建事件泵持有，宿主渲染 overlay 时读它）。
    pub fn open_modals(&self) -> &[String] {
        &self.modal_stack
    }

    /// 打开 modal（事件泵 OpenModal 拦截入口）：存在性 + 去重 + 宿主
    /// opener 确认；返回是否真的打开了。
    fn open_modal(&mut self, modal_id: &str) -> bool {
        if self.host.modal_of(modal_id).is_none() || self.modal_stack.iter().any(|m| m == modal_id)
        {
            return false;
        }
        if let Some(opener) = &self.modal_opener
            && !opener(modal_id)
        {
            return false;
        }
        self.modal_stack.push(modal_id.to_string());
        true
    }

    /// 关闭 modal（`__close` 拦截 / esc / backdrop / 宿主主动关闭共用）：
    /// 出栈 + 回调宿主 closer + 自动回投 `modal_closed` 钩子（原先是宿主
    /// 侧字符串约定样板，现在内建）。返回被关闭的 modal id。
    pub fn close_modal(&mut self, modal_id: Option<&str>) -> Option<String> {
        let id = modal_id
            .map(str::to_string)
            .or_else(|| self.modal_stack.last().cloned())?;
        self.modal_stack.retain(|m| m != &id);
        if let Some(closer) = &self.modal_closer {
            closer(&id);
        }
        // modal_closed 是定向事件：只回投给声明它的插件。modal 可能没经桥
        // 渲染过，归属以注册表为准，桥的记录兜底（已卸载的插件收不到）。
        let owner = self
            .host
            .modal_of(&id)
            .map(|m| m.plugin_id)
            .or_else(|| self.surface_owners.get(&id).cloned());
        if let Some(owner) = owner {
            let _ =
                self.host
                    .call_hook_to(&owner, "modal_closed", serde_json::json!({ "modal": id }));
        }
        Some(id)
    }

    /// 记下界面归属：之后这个界面的 `ui_event` 只投给 `plugin_id`。
    fn track_surface(&mut self, surface: &str, plugin_id: &str) {
        self.surface_owners
            .insert(surface.to_string(), plugin_id.to_string());
    }

    /// `ui_event` 只投给界面归属插件登记的钩子。控件 id 只在插件内唯一，
    /// 广播会让别的插件收到这个界面的全部事件（含输入内容）。
    fn deliver_ui_event(
        &self,
        surface: &str,
        payload: serde_json::Value,
    ) -> Vec<pluginkit::HookOutcome> {
        match self.surface_owners.get(surface) {
            Some(owner) => self.host.call_hook_to(owner, "ui_event", payload),
            None => {
                tracing::warn!(
                    target: "pluginkit_gpui",
                    surface,
                    "ui_event 的界面归属未知，已丢弃；桥外自渲染的插件界面请改走 render_plain_tree"
                );
                Vec::new()
            }
        }
    }

    /// 内建事件泵（roadmap §4.3）：宿主把 `UiEventTarget::on_ui_event`
    /// 的实现换成这一行调用，即可获得 OpenModal / `__close` / modal_closed
    /// / ui_event 转投全套内建行为。宿主接入总共三步：
    ///
    /// 1. 需要门禁时 `set_modal_opener`（可省，缺省全允许）；
    /// 2. 需要关闭收尾时 `set_modal_closer`（可省，缺省无操作）；
    /// 3. `on_ui_event` 里调 `self.bridge.dispatch_standard(ev, cx)`。
    ///
    /// 转投 `ui_event` 钩子的脚本错误走 `tracing::warn`（桥不持有宿主
    /// 日志通道）；modal 栈由桥持有（`open_modals()` 读，`close_modal`
    /// 主动关），宿主视图不再自维护 open_modals 列表。
    pub fn dispatch_standard<V: UiEventTarget>(&mut self, ev: UiEvent, cx: &mut Context<V>) {
        match &ev.kind {
            UiEventKind::OpenModal(modal_id) => {
                self.open_modal(modal_id);
            }
            // `__close` 是魔法控件 id：modal 树里点它 = 关闭所在 modal
            // （sink 的 panel 即 modal id，与历史约定一致）
            UiEventKind::Click
                if ev.control == "__close" && self.modal_stack.contains(&ev.panel) =>
            {
                self.close_modal(Some(ev.panel.as_str()));
            }
            _ => {
                let payload = serde_json::to_value(&ev).unwrap_or(serde_json::Value::Null);
                for outcome in self.deliver_ui_event(&ev.panel, payload) {
                    if let Err(e) = outcome.result {
                        tracing::warn!(
                            plugin = %outcome.plugin_id,
                            error = %e,
                            "插件 ui_event 处理错误"
                        );
                    }
                }
            }
        }
        cx.notify();
    }

    /// 库视图翻页事件拦截（ui-customization.md §3 / P2）：事件 `data` 里
    /// 带 `__page` 魔法键（数字 = **相对** ±1，与 `__close` 魔法 id 同风格
    /// 的宿主保留语义）→ 返回页码增量，宿主自行换页并重调 render_fn。
    ///
    /// 纯函数（可单测）：只认 object map 里的整数值（rhai 整数经 JSON
    /// 序列化就是数字）；`__page` 缺失 / 非对象 / 非数字都返回 None，事件
    /// 照走 `ui_event` hook。只有**当前激活视图面板**的事件才进宿主拦截
    /// （调用方按 panel id 过滤），其余面板不受影响——panel/page 的
    /// `dispatch_standard` 语义不动。
    pub fn library_view_page_delta(ev: &UiEvent) -> Option<i64> {
        ev.data.as_ref()?.get("__page")?.as_i64()
    }

    /// 当前全部面板声明（每次即时查注册表，装卸即时生效）。
    pub fn panels(&self) -> Vec<PanelEntry> {
        self.host.panels()
    }

    pub fn error_for(&self, panel_id: &str) -> Option<&PanelError> {
        self.errors.get(panel_id)
    }

    /// 查插件声明的 modal（打开前校验 + 拿标题）。
    pub fn modal_of(&self, modal_id: &str) -> Option<pluginkit::ModalEntry> {
        self.host.modal_of(modal_id)
    }

    /// 查插件声明的平铺页面（打开前校验 + 拿标题）。
    pub fn page_of(&self, page_id: &str) -> Option<pluginkit::PageEntry> {
        self.host.page_of(page_id)
    }

    /// 渲染插件 modal 内容（调 open_fn 取描述树；sink 的 panel = modal id，
    /// 事件照常回投 ui_event 钩子，宿主按约定拦截 `__close` 关闭）。
    pub fn render_modal<V: UiEventTarget>(
        &mut self,
        modal: &pluginkit::ModalEntry,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Result<gpui_kit::AnyElement, String> {
        self.render_scrolled_tree(
            ScrolledFn {
                plugin_id: &modal.plugin_id,
                fn_name: &modal.open_fn,
                args: &[],
                id: &modal.id,
                kind: "modal",
            },
            window,
            cx,
        )
    }

    /// 渲染插件平铺页面（Page）内容：与 modal 同一描述树渲染路径，滚动
    /// 状态独立（`page:{id}` 键）。
    pub fn render_page<V: UiEventTarget>(
        &mut self,
        page: &pluginkit::PageEntry,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Result<gpui_kit::AnyElement, String> {
        self.render_scrolled_tree(
            ScrolledFn {
                plugin_id: &page.plugin_id,
                fn_name: &page.open_fn,
                args: &[],
                id: &page.id,
                kind: "page",
            },
            window,
            cx,
        )
    }

    /// 带参渲染口（ui-customization.md §3 / P2 库视图）：与 render_page
    /// 同一渲染路径（调 fn 取树 → 渲染 → 滚动包装），但函数名与入参由
    /// 调用方经 [`ScrolledFn`] 指定。`kind` 参与滚动句柄与元素 id 的命名
    /// 空间（传 "libview" 等自选前缀即可与 page/modal 互不干扰）。anyemu
    /// 的库列表视图因 ctx 缓存与失败回落的取数逻辑在宿主侧（PluginCenter
    /// 自行 call_plugin_fn 加 parse_tree 后走 render_plain_tree），不走此
    /// 口——此口留给无需宿主缓存的简单带参场景。
    pub fn render_scrolled_fn<V: UiEventTarget>(
        &mut self,
        f: ScrolledFn<'_>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Result<gpui_kit::AnyElement, String> {
        self.render_scrolled_tree(f, window, cx)
    }

    /// modal/page 共用的描述树渲染：按 [`ScrolledFn`] 定位调 fn 取树 →
    /// 渲染（Input/Slider 拦截）→ 滚动区加 Scrollbar 兄弟 overlay（anyemu
    /// 惯例）。
    fn render_scrolled_tree<V: UiEventTarget>(
        &mut self,
        f: ScrolledFn<'_>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Result<gpui_kit::AnyElement, String> {
        let ScrolledFn { id, kind, .. } = f;
        let content = self.render_fn_tree(f, window, cx)?;
        // 内容包滚动约束：插件内容高度不可控（如预览候选列表），溢出
        // 面边界会画出容器之外。
        Ok(self.in_scroll_area(&format!("{kind}:{id}"), content))
    }

    /// `content` 包进一个滚动区（滚动句柄按 `key` 跨帧保持，Scrollbar 是
    /// 兄弟 overlay）。元素 id 由 `key` 派生：`modal:x` → `modal-scroll-x`。
    fn in_scroll_area(&mut self, key: &str, content: gpui_kit::AnyElement) -> gpui_kit::AnyElement {
        let scroll = self.scrolls.entry(key.to_string()).or_default().clone();
        // 滚动区 + Scrollbar 兄弟 overlay（anyemu 惯例）。scroller 显式
        // flex_col + flex_1 约束高度（缺省 taffy 主轴是 row，不约束高度
        // 的话内容撑开容器，overflow 永远不产生——实测滚动失效）。
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id(SharedString::from(key.replace(':', "-scroll-")))
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(content),
            )
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::new(&scroll)
                        .axis(ScrollbarAxis::Vertical)
                        .viewport_from_layout(),
                ),
            )
            .into_any_element()
    }

    /// 渲染宿主界面里的一个扩展点：插件用 `register_extension(kind, …)`
    /// 登记到这个种类的贡献，按登记顺序从上到下排起来，整体是一个滚动区
    /// （放进高度受限的容器才会滚，同面板）。返回的元素放进宿主自己界面的
    /// 任意位置。没有登记时是空元素，不占地方。
    ///
    /// 每条贡献的渲染函数无参调用，出错只在那一条的位置显示原因并写进
    /// 插件日志，连错只熔断这一条。它的控件事件照常回投 `ui_event`，
    /// `panel` 是 `<种类>/<插件 id>/<登记 id>`。导航登记表不在这里发布：
    /// 宿主在同一帧的末尾调 `publish_nav_items`（同页面、modal）。
    pub fn render_extension_point<V: UiEventTarget>(
        &mut self,
        kind: &str,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> gpui_kit::AnyElement {
        let entries = self.host.extensions_of(kind);
        if entries.is_empty() {
            return div().into_any_element();
        }
        let mut stack = div()
            .flex()
            .flex_col()
            .gap(px(self.theme().gap_lg))
            .w_full();
        for entry in &entries {
            stack = stack.child(self.render_extension(kind, entry, window, cx));
        }
        self.in_scroll_area(&format!("ext:{kind}"), stack.into_any_element())
    }

    /// 扩展点的一条贡献，整条是一个滚动区。[`Self::render_extension_point`]
    /// 把它们竖着排；`ExtensionTabs` 把每条画成一页。
    pub fn render_extension<V: UiEventTarget>(
        &mut self,
        kind: &str,
        entry: &pluginkit::ExtensionEntry,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> gpui_kit::AnyElement {
        let id = if entry.id.is_empty() {
            // 匿名登记按它在表里的序号认
            format!(
                "#{}",
                self.host
                    .extensions_of(kind)
                    .iter()
                    .position(|e| {
                        e.plugin_id == entry.plugin_id
                            && e.id == entry.id
                            && e.fn_name == entry.fn_name
                    })
                    .unwrap_or(0)
            )
        } else {
            entry.id.clone()
        };
        let key = format!("{kind}/{}/{id}", entry.plugin_id);
        let content = self.render_fn_tree(
            ScrolledFn {
                plugin_id: &entry.plugin_id,
                fn_name: &entry.fn_name,
                args: &[],
                id: &key,
                kind: "扩展点",
            },
            window,
            cx,
        );
        let content = match content {
            Ok(content) => content,
            Err(err) => {
                let theme = self.theme();
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(theme.danger))
                    .child(format!("⚠ 扩展点 {key} 出错: {err}"))
                    .into_any_element()
            }
        };
        self.in_scroll_area(&format!("ext:{key}"), content)
    }

    /// 按 [`ScrolledFn`] 定位：调插件函数取描述树并渲染（Input/Slider
    /// 拦截），不包滚动。modal、page 和扩展点共用。
    fn render_fn_tree<V: UiEventTarget>(
        &mut self,
        f: ScrolledFn<'_>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Result<gpui_kit::AnyElement, String> {
        let ScrolledFn {
            plugin_id,
            fn_name: open_fn,
            args,
            id,
            kind,
        } = f;
        self.track_surface(id, plugin_id);
        // 带界面归属：渲染函数连错只熔断这个界面，插件的其余部分照常
        let value = self
            .host
            .call_plugin_fn_at(
                plugin_id,
                &format!("{kind} {id:?}"),
                open_fn,
                args,
                self.render_budget(),
            )
            .map_err(|e| {
                // 熔断中的界面不重复写日志：核心在熔断那一刻告警过，而
                // 渲染每帧都跑
                let tripped = matches!(e, PluginError::Tripped { .. });
                let m = match e {
                    PluginError::Runtime(m) => m,
                    other => other.to_string(),
                };
                // 渲染错误双通道：页面照旧显示给用户，同时进插件日志面板
                // ——只在页面上显示的话，作者无从定位（本插件日志一条不剩）。
                if !tripped {
                    self.host.log_plugin(
                        plugin_id,
                        pluginkit::LogLevel::Error,
                        &format!("{kind} {id:?} 渲染失败（{open_fn}）: {m}"),
                    );
                }
                m
            })?;
        let tree = parse_tree(&value).map_err(|e| {
            // 描述树形状错误同理：脚本「跑成功」但产出了宿主渲染不了的树
            //（如 children 传了单对象而非数组），单看页面提示很难对上号。
            self.host.log_plugin(
                plugin_id,
                pluginkit::LogLevel::Error,
                &format!("{kind} {id:?} 描述树形状错误（{open_fn}）: {e}"),
            );
            e.to_string()
        })?;
        let mut tree = tree;
        self.vet_images(plugin_id, &mut tree);
        let sink = Sink::<V>::new(id.to_string(), &cx.entity());
        let theme = self.theme();
        let content = self.render_controlled(
            RenderCx {
                plugin_id,
                zone: None,
                sink: &sink,
                theme: &theme,
                nav_cols: None,
            },
            &tree,
            window,
            cx,
        );
        Ok(content)
    }

    /// 渲染一棵宿主自管的描述树（宿主已 parse_tree、可能还做了缓存——
    /// anyemu 游戏 chrome 层是首个用例）：事件 sink 的 panel = `panel_id`
    /// （照常回投 ui_event 钩子），Input/Slider/Tabs 等动态控件实体键与
    /// modal/page 同一命名空间，`x_*` 节点查宿主渲染器注册表。
    ///
    /// 与 [`Self::render_page`] / [`Self::render_modal`] 的差别：无滚动
    /// 包装——chrome 是画布的布局替换层，滚动语义归插件自己用 scroll
    /// 节点声明，宿主不再代包一层。`publish` 控制渲染结尾是否发布导航
    /// 登记表（谁渲染谁发布）：游戏 chrome 帧传 true（游戏分支没有别的
    /// 发布点）；**与停靠面板同帧渲染的场景传 false**（如 anyemu 库页
    /// 插件视图——树先渲染进 nav_sink，render_docked 结尾统一发布，提前
    /// take 会把视图的登记项冲掉）。
    pub fn render_plain_tree<V: UiEventTarget>(
        &mut self,
        plugin_id: &str,
        panel_id: &str,
        tree: &UiNode,
        publish: bool,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> gpui_kit::AnyElement {
        self.track_surface(panel_id, plugin_id);
        // 树是借来的：有图片才复制一份来改写，没有就原样渲染
        let vetted = has_images(tree).then(|| {
            let mut copy = tree.clone();
            self.vet_images(plugin_id, &mut copy);
            copy
        });
        let tree = vetted.as_ref().unwrap_or(tree);
        let sink = Sink::<V>::new(panel_id.to_string(), &cx.entity());
        // 主题快照取一次，整棵树共用（渲染期间不再碰锁，同 render_panel）
        let theme = self.theme();
        let content = self.render_controlled(
            RenderCx {
                plugin_id,
                zone: None,
                sink: &sink,
                theme: &theme,
                nav_cols: None,
            },
            tree,
            window,
            cx,
        );
        if publish {
            self.publish_nav_items();
        }
        content
    }

    /// 渲染一个插件面板（整面板一个滚动区）。
    pub fn render_panel<V: UiEventTarget>(
        &mut self,
        panel: &PanelEntry,
        zone: &'static str,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> gpui_kit::AnyElement {
        match self.try_render_panel(panel, zone, window, cx) {
            Ok(el) => el,
            Err(err) => {
                self.errors.insert(
                    panel.id.clone(),
                    PanelError {
                        plugin_id: panel.plugin_id.clone(),
                        panel_id: panel.id.clone(),
                        error: err.clone(),
                    },
                );
                div()
                    .text_size(px(13.0))
                    .text_color(rgb(self.theme().danger))
                    .child(format!("⚠ 面板 {} 出错: {err}", panel.id))
                    .into_any_element()
            }
        }
    }

    fn try_render_panel<V: UiEventTarget>(
        &mut self,
        panel: &PanelEntry,
        zone: &'static str,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> Result<gpui_kit::AnyElement, String> {
        self.track_surface(&panel.id, &panel.plugin_id);
        let value = self
            .host
            .call_plugin_fn_at(
                &panel.plugin_id,
                &format!("面板 {:?}", panel.id),
                &panel.render_fn,
                &[],
                self.render_budget(),
            )
            .map_err(|e| {
                // 与 page/modal 同款双通道：显示 + 插件日志；熔断中的不重复写
                let tripped = matches!(e, PluginError::Tripped { .. });
                let m = match e {
                    PluginError::Runtime(m) => m,
                    other => other.to_string(),
                };
                if !tripped {
                    self.host.log_plugin(
                        &panel.plugin_id,
                        pluginkit::LogLevel::Error,
                        &format!("panel {:?} 渲染失败（{}）: {m}", panel.id, panel.render_fn),
                    );
                }
                m
            })?;
        let tree = parse_tree(&value).map_err(|e| {
            self.host.log_plugin(
                &panel.plugin_id,
                pluginkit::LogLevel::Error,
                &format!(
                    "panel {:?} 描述树形状错误（{}）: {e}",
                    panel.id, panel.render_fn
                ),
            );
            e.to_string()
        })?;
        let mut tree = tree;
        self.vet_images(&panel.plugin_id, &mut tree);

        let sink = Sink::<V>::new(panel.id.clone(), &cx.entity());
        // 主题快照取一次，整棵面板树共用（渲染期间不再碰锁）
        let theme = self.theme();
        let content = self.render_controlled(
            RenderCx {
                plugin_id: &panel.plugin_id,
                zone: Some(zone),
                sink: &sink,
                theme: &theme,
                nav_cols: None,
            },
            &tree,
            window,
            cx,
        );
        // 滚动句柄按 plugin:panel 复合键存（防同名遗留问题）
        let scroll = self
            .scrolls
            .entry(format!("{}:{}", panel.plugin_id, panel.id))
            .or_default()
            .clone();
        // 滚动区 + Scrollbar 必须是兄弟 overlay（anyemu 惯例，见 library.rs 注释）
        let area = div()
            .flex_1()
            .min_h_0()
            .relative()
            .child(
                div()
                    .id(SharedString::from(format!(
                        "scroll-{}-{}",
                        panel.plugin_id, panel.id
                    )))
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(content),
            )
            .child(
                div().absolute().inset_0().child(
                    Scrollbar::new(&scroll)
                        .axis(ScrollbarAxis::Vertical)
                        .viewport_from_layout(),
                ),
            );
        self.errors.remove(&panel.id);
        Ok(area.into_any_element())
    }

    /// 渲染前校验树里的图片路径：只放行插件自己的文件沙箱和宿主放行的
    /// 目录（`PluginHost::resolve_image`），换成规范化后的绝对路径；其余
    /// 清空路径（画「图片不可用」）。只经桥的入口生效：宿主自己拿树去调
    /// `render_node` 不经过这里。
    fn vet_images(&mut self, plugin_id: &str, tree: &mut UiNode) {
        map_images(tree, &mut |path| {
            // 空路径是上一帧已经拒掉的，不再解析也不再告警
            if path.is_empty() {
                return String::new();
            }
            match self.host.resolve_image(plugin_id, path) {
                Some(resolved) => resolved.to_string_lossy().into_owned(),
                None => {
                    self.notice(
                        plugin_id,
                        &format!("图片 {path:?} 读不到，或不在该插件可显示的目录内"),
                    );
                    String::new()
                }
            }
        });
    }

    /// 宿主描述文件给 `x_*` 控件声明了权限、而插件没有该权限（清单没申请
    /// 或授权集没给）时，返回占位说明；没声明权限或插件有权限返回 None。
    fn custom_node_denied(&mut self, plugin_id: &str, ty: &str) -> Option<String> {
        let permission = self
            .host
            .host_descriptor()?
            .ui_nodes
            .iter()
            .find(|node| node.ty == ty)
            .map(|node| node.permission.clone())
            .filter(|permission| !permission.is_empty())?;
        if self
            .host
            .plugin_permissions(plugin_id)
            .is_some_and(|permissions| permissions.contains(&permission))
        {
            return None;
        }
        self.notice(
            plugin_id,
            &format!("描述树里的 {ty:?} 节点要求 {permission:?} 权限，本插件没有"),
        );
        Some(format!("需要 {permission:?} 权限"))
    }

    /// 写一条插件告警，同一个插件同一条内容只写一次。
    fn notice(&mut self, plugin_id: &str, message: &str) {
        if self.noticed.insert(format!("{plugin_id}\0{message}")) {
            self.host
                .log_plugin(plugin_id, pluginkit::LogLevel::Warn, message);
        }
    }

    /// 处理 input/slider 两类带宿主侧实体的控件，其余转纯渲染器。
    /// `rcx.theme` 由渲染入口快照后传入（见 [`UiBridge::theme`]）——递归
    /// 期不回头碰共享引用，借用关系也简单（&mut self 与 &theme 并存）。
    fn render_controlled<V: UiEventTarget>(
        &mut self,
        rcx: RenderCx<'_, V>,
        node: &UiNode,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> gpui_kit::AnyElement {
        // 解包成局部绑定：函数体沿用散参命名，递归点直接回传 rcx（Copy）
        let RenderCx {
            plugin_id,
            zone,
            sink,
            theme,
            nav_cols,
        } = rcx;
        match node {
            UiNode::Input {
                id,
                value,
                placeholder,
            } => {
                // 导航登记（roadmap §4.6）：input 进表，confirm 语义 =
                // 仅聚焦/取消聚焦（NavActivate::Input，不产生 UiEvent——
                // 避免手柄误触发改值，见变体注释）。聚焦态画 accent 环。
                let mut nav = crate::render::NavRegistry {
                    items: &self.nav_sink,
                    focus: &self.nav_focus,
                    zone,
                    focused_bounds: Some(self.focused_item_bounds.clone()),
                };
                let focused =
                    nav.register(&sink.panel, id, crate::render::NavActivate::Input, nav_cols);
                let key = (plugin_id.to_string(), id.clone());
                let entity = self.inputs.entry(key.clone()).or_insert_with(|| {
                    cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder(placeholder.clone())
                            .default_value(value.clone())
                    })
                });
                // 树是状态唯一真源：脚本改树里的 value → 推进实体
                // （set_value 不发 InputEvent，不会绕回插件）。用户打字只改
                // 实体、树值不变（比对 input_tree_values）→ 不推，否则每次
                // 渲染都会把输入框冲回旧树值（slider 没有这问题：拖拽中树值
                // 跟着手势走）。
                let tree_changed =
                    self.input_tree_values.get(&key).map(String::as_str) != Some(value.as_str());
                if tree_changed && entity.read(cx).value().as_ref() != value {
                    let e = entity.clone();
                    let v = value.clone();
                    e.update(cx, |st, sctx| st.set_value(v, window, sctx));
                }
                self.input_tree_values.insert(key.clone(), value.clone());
                let sub_key = ("input".into(), plugin_id.into(), id.clone());
                self.subs.entry(sub_key).or_insert_with(|| {
                    let sink = sink.clone();
                    let ctl = id.clone();
                    // InputEvent::Change 是单元变体，值从实体读
                    cx.subscribe(entity, move |this, entity, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let text = entity.read(cx).value().to_string();
                            let ev = sink.event(ctl.clone(), UiEventKind::Change(text), None);
                            this.on_ui_event(ev, cx);
                        }
                    })
                });
                let ds = format!("ui-input-{}-{id}", sink.panel);
                let el = div()
                    .w_full()
                    .debug_selector(move || ds.clone())
                    .child(Input::new(entity).w_full())
                    .into_any_element();
                if focused {
                    crate::render::focus_overlay(el, theme)
                } else {
                    el
                }
            }
            UiNode::Scroll {
                id,
                max_height,
                children,
            } => {
                // 滚动区包装：句柄按 plugin:scroll:id 跨帧保持（滚动位置
                // 不因重渲染丢失）。children 收进 vstack 后整体可滚，
                // Scrollbar 兄弟 overlay（anyemu 惯例，见 library.rs 注释）。
                let scroll = self
                    .scrolls
                    .entry(format!("{plugin_id}:scroll:{id}"))
                    .or_default()
                    .clone();
                let mut kids = div().flex().flex_col().gap(px(theme.gap_lg)).w_full();
                for c in children {
                    kids = kids.child(self.render_controlled(rcx, c, window, cx));
                }
                // 无 max_height：flex_1 占满有界父容器（父容器高度受限时
                // 产生溢出才能滚）；有 max_height：按声明值截断。
                let mut scroller = div()
                    .id(SharedString::from(format!(
                        "plugin-scroll-{plugin_id}-{id}"
                    )))
                    .overflow_y_scroll()
                    .track_scroll(&scroll)
                    .child(kids);
                if let Some(h) = max_height {
                    scroller = scroller.max_h(px(*h));
                } else {
                    scroller = scroller.flex_1().min_h_0();
                }
                div()
                    .relative()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(scroller)
                    .child(
                        div().absolute().inset_0().child(
                            Scrollbar::new(&scroll)
                                .id(SharedString::from(format!(
                                    "plugin-scroll-{plugin_id}-{id}-bar"
                                )))
                                .axis(ScrollbarAxis::Vertical)
                                .viewport_from_layout(),
                        ),
                    )
                    .into_any_element()
            }
            UiNode::Slider {
                id,
                value,
                min,
                max,
            } => {
                // 注册为一个导航项：聚焦后 ←→ 调值（宿主发 Slide）。
                // 走 NavRegistry::register（与纯渲染器同一份登记/焦点逻辑，
                // 此前是手写复刻，已出现过两份走样）。
                let mut nav = crate::render::NavRegistry {
                    items: &self.nav_sink,
                    focus: &self.nav_focus,
                    zone,
                    focused_bounds: Some(self.focused_item_bounds.clone()),
                };
                let focused = nav.register(
                    &sink.panel,
                    id,
                    crate::render::NavActivate::Slider {
                        value: *value,
                        min: *min,
                        max: *max,
                    },
                    nav_cols,
                );
                let key = (plugin_id.to_string(), id.clone());
                let (min32, max32, val32) = (*min as f32, *max as f32, *value as f32);
                let entity = self.sliders.entry(key).or_insert_with(|| {
                    cx.new(|_| {
                        SliderState::new()
                            .min(min32)
                            .max(max32)
                            .default_value(val32)
                    })
                });
                // 树是状态唯一真源：导航 ←→ 调值 / 脚本改值后树里的 value
                // 变了，但滑杆视觉读的是实体（只在创建时播种）——不同步的
                // 话手柄/键盘调值时树文字变了、滑杆钮纹丝不动（实测踩坑）。
                // set_value 只 notify 不发 SliderEvent，不会绕回插件。
                if (entity.read(cx).value().end() - val32).abs() > 0.01 {
                    let e = entity.clone();
                    e.update(cx, |st, sctx| st.set_value(val32, window, sctx));
                }
                let sub_key = ("slider".into(), plugin_id.into(), id.clone());
                self.subs.entry(sub_key).or_insert_with(|| {
                    let sink = sink.clone();
                    let ctl = id.clone();
                    cx.subscribe(entity, move |this, _e, event: &SliderEvent, cx| {
                        if let SliderEvent::Change(v) = event {
                            let ev =
                                sink.event(ctl.clone(), UiEventKind::Slide(v.end() as f64), None);
                            this.on_ui_event(ev, cx);
                        }
                    })
                });
                let ds = format!("ui-slider-{}-{id}", sink.panel);
                let el = div()
                    .w_full()
                    .debug_selector(move || ds.clone())
                    .child(Slider::new(entity).w_full())
                    .into_any_element();
                if focused {
                    crate::render::focus_overlay(el, theme)
                } else {
                    el
                }
            }
            UiNode::Tabs { id, tabs, active } => {
                // 激活态按 `tabs:{panel}:{id}` 键跨帧保持（同 scroll 句柄的
                // 从紧哲学：同名控件跨帧/跨树重渲染不丢切换）。entry 语义
                // 天然落实「树 active 只作初值」：实体已有 Cell 时 or_insert
                // 直接返回旧值，树里每帧重发的 active 不再回写——否则脚本
                // ui_refresh 会把用户的 tab 切换冲回初值（同 input 树值的
                // 既有坑）。
                let key = format!("tabs:{}:{}", sink.panel, id);
                let cell = self
                    .tabs_active
                    .entry(key)
                    .or_insert_with(|| Rc::new(Cell::new(active.unwrap_or(0))))
                    .clone();
                // tab 数随树变化（脚本增删 tab），越界钳回有效范围；
                // 空 tabs 时 saturating_sub 兜住不 panic（bar 为空排）
                let active_idx = cell.get().min(tabs.len().saturating_sub(1));
                // tab 头一排：视觉照抄 dock.rs 多面板 tab 条（激活项 accent
                // 下划线），颜色/圆角全走 Theme token；条高/内边距/间隙是
                // 组件几何留字面量（同 dock 惯例）。不进 NavRegistry：tab
                // 头的手柄导航本期不做。
                let mut bar = div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .h(px(28.0))
                    .px(px(6.0))
                    .border_b_1()
                    .border_color(gpui_kit::rgba(theme.hairline_rgba()));
                for (i, (label, _kids)) in tabs.iter().enumerate() {
                    let is_active = i == active_idx;
                    // 'static 点击闭包在构造期生成：捕获激活 Cell + sink。
                    // 点击 = 本地切换（Cell）+ Change(label) 回投（脚本可
                    // 同步状态；emit 内含 notify，脚本不处理也不影响本地
                    // 切换生效）。
                    let cell = cell.clone();
                    let sink = sink.clone();
                    let ctl = id.clone();
                    // 闭包与 tab 标签各用一份 label（闭包是 'static，不能
                    // 与渲染期子节点共享同一 String）
                    let emit_label = label.clone();
                    // hover 文字色先取值再进闭包（'static 不能借 &Theme，同 Card）
                    let hover_text = rgb(theme.text);
                    let ds = format!("ui-tabs-{}-{id}-{i}", sink.panel);
                    let mut tab = div()
                        .id(SharedString::from(format!(
                            "plugin-tabs-{}-{id}-{i}",
                            sink.panel
                        )))
                        // debug_selector：测试/宿主 devtools 按它取框（同 item）
                        .debug_selector(move || ds.clone())
                        .flex()
                        .flex_row()
                        .items_center()
                        .h(px(26.0))
                        .px(px(8.0))
                        .rounded(px(theme.radius_md))
                        .cursor_pointer()
                        .text_color(rgb(if is_active {
                            theme.text
                        } else {
                            theme.text_muted
                        }))
                        .hover(move |s| s.text_color(hover_text))
                        .on_click(move |_: &ClickEvent, _window, cx| {
                            cell.set(i);
                            sink.emit(ctl.clone(), UiEventKind::Change(emit_label.clone()), cx);
                        });
                    if is_active {
                        // accent 下划线标识激活 tab（alpha 走 Theme.accent_strong）
                        tab = tab
                            .border_b_2()
                            .border_color(gpui_kit::rgba(theme.accent_rgba()));
                    }
                    bar = bar.child(
                        tab.child(
                            div()
                                .truncate()
                                .text_size(px(11.0))
                                .font_weight(if is_active {
                                    FontWeight::MEDIUM
                                } else {
                                    FontWeight::NORMAL
                                })
                                .child(label.clone()),
                        ),
                    );
                }
                // 只渲染激活 tab 的 children（非激活不进帧——隐藏控件不参与
                // 命中测试/导航），且走 render_controlled 递归以拦 Input/TextArea
                let mut content = div()
                    .flex()
                    .flex_col()
                    .gap(px(theme.gap_lg))
                    .w_full()
                    .pt(px(6.0));
                if let Some((_label, kids)) = tabs.get(active_idx) {
                    for c in kids {
                        content = content.child(self.render_controlled(rcx, c, window, cx));
                    }
                }
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .child(bar)
                    .child(content)
                    .into_any_element()
            }
            UiNode::TextArea {
                id,
                value,
                placeholder,
                rows,
            } => {
                // 多行输入（v1.3）：gpui-kit 有现成多行组件 Textarea
                // （gpui-component input 模块，TextareaState = 多行模式
                // InputBaseState，与 InputState 同一套编辑引擎），直接用、
                // 无降级。事件语义与 input 完全一致（InputEvent::Change →
                // Change(全文)）。不进导航表：input 的 confirm 语义已收敛
                // 为「仅聚焦」（NavActivate::Input 不产生 UiEvent，防手柄
                // 误触发改值），多行输入聚焦后还有换行/滚动交互，手柄侧
                // 更复杂，本期不做。
                let key = (plugin_id.to_string(), id.clone());
                let entity = self.textareas.entry(key.clone()).or_insert_with(|| {
                    cx.new(|cx| {
                        TextareaState::new(window, cx)
                            .placeholder(placeholder.clone())
                            .default_value(value.clone())
                    })
                });
                // 双写防冲机制照抄 input 路径（input_tree_values 模式）：
                // 树值只作初值/外部写回，用户打字只改实体、树值不动（否则
                // 每次渲染都会把输入冲回旧树值）。set_value 不发 InputEvent，
                // 不会绕回插件。
                let tree_changed =
                    self.textarea_tree_values.get(&key).map(String::as_str) != Some(value.as_str());
                if tree_changed && entity.read(cx).value().as_ref() != value {
                    let e = entity.clone();
                    let v = value.clone();
                    e.update(cx, |st, sctx| st.set_value(v, window, sctx));
                }
                self.textarea_tree_values.insert(key.clone(), value.clone());
                let sub_key = ("textarea".into(), plugin_id.into(), id.clone());
                self.subs.entry(sub_key).or_insert_with(|| {
                    let sink = sink.clone();
                    let ctl = id.clone();
                    // InputEvent::Change 是单元变体，值从实体读（与 input 同源）
                    cx.subscribe(entity, move |this, entity, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            let text = entity.read(cx).value().to_string();
                            let ev = sink.event(ctl.clone(), UiEventKind::Change(text), None);
                            this.on_ui_event(ev, cx);
                        }
                    })
                });
                // rows → 高度：行高约 20px + 上下内边距 12px（组件几何近似；
                // rows 已在解析层钳 2..=12，高度上界可控不撑爆面板）
                let ds = format!("ui-textarea-{}-{id}", sink.panel);
                div()
                    .w_full()
                    .debug_selector(move || ds.clone())
                    .child(
                        Textarea::new(entity)
                            .h(px(*rows as f32 * 20.0 + 12.0))
                            .w_full(),
                    )
                    .into_any_element()
            }
            UiNode::ChipRow {
                id,
                max_visible,
                children,
            } => {
                // 折叠切分是纯函数（render::chip_row_split，可单测）；展开
                // 态按 `chiprow:{panel}:{id}` 键跨帧保持（entry 语义同 tabs）。
                // 不进导航表：+N/收起是纯本地视图态（不回投 ui_event），手柄
                // 导航本期不覆盖。
                let key = format!("chiprow:{}:{}", sink.panel, id);
                let cell = self
                    .chiprow_expanded
                    .entry(key)
                    .or_insert_with(|| Rc::new(Cell::new(false)))
                    .clone();
                let expanded = cell.get();
                let (visible, hidden) =
                    crate::render::chip_row_split(children, *max_visible as usize, expanded);
                let mut row = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(theme.gap))
                    .w_full();
                for c in &visible {
                    row = row.child(self.render_controlled(rcx, c, window, cx));
                }
                // +N chip：tone 跟随最后一个可见 chip（视觉延续）；点击本地
                // 展开（Cell 翻转 + notify，无 ui_event——脚本无感的视图态）。
                if hidden > 0 {
                    let accent = matches!(visible.last(),
                        Some(UiNode::Chip { tone, .. }) if tone == "accent");
                    let cell = cell.clone();
                    let sink = sink.clone();
                    let ds = format!("ui-chiprow-{}-{id}-more", sink.panel);
                    row = row.child(
                        div()
                            .id(SharedString::from(format!(
                                "plugin-chiprow-{}-{id}-more",
                                sink.panel
                            )))
                            .debug_selector(move || ds.clone())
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
                            .cursor_pointer()
                            .on_click(move |_: &ClickEvent, _window, cx| {
                                cell.set(true);
                                sink.notify(cx);
                            })
                            .child(format!("+{hidden}")),
                    );
                } else if expanded && children.len() > *max_visible as usize {
                    // 展开态的收起 chip（同 chip 皮肤、弱化 tone）：再点一次
                    // 恢复折叠。折叠数 > 0 才可能出现（ children ≤ max_visible
                    // 时没有折叠语义）
                    let cell = cell.clone();
                    let sink = sink.clone();
                    let ds = format!("ui-chiprow-{}-{id}-less", sink.panel);
                    row = row.child(
                        div()
                            .id(SharedString::from(format!(
                                "plugin-chiprow-{}-{id}-less",
                                sink.panel
                            )))
                            .debug_selector(move || ds.clone())
                            .flex()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(theme.radius_sm))
                            .text_size(px(10.0))
                            .text_color(rgb(theme.text_muted))
                            .bg(gpui_kit::rgba(theme.chip_bg_rgba(false)))
                            .cursor_pointer()
                            .on_click(move |_: &ClickEvent, _window, cx| {
                                cell.set(false);
                                sink.notify(cx);
                            })
                            .child("收起"),
                    );
                }
                row.into_any_element()
            }
            UiNode::VStack { children, .. }
            | UiNode::HStack { children, .. }
            | UiNode::List { children }
            | UiNode::Grid { children, .. } => {
                // 容器构建与纯渲染器共用（render::build_container）；
                // 子节点递归回本函数以拦 Input/Slider。Grid 对子树覆盖
                // nav_cols（最近 Grid 祖先优先），其余容器继承。
                let grid_cols = match node {
                    UiNode::Grid { columns, .. } => Some(*columns as usize),
                    _ => None,
                };
                let mut child_rcx = rcx;
                child_rcx.nav_cols = grid_cols.or(nav_cols);
                crate::render::build_container(node, children, theme, |child, _| {
                    self.render_controlled(child_rcx, child, window, cx)
                })
            }
            UiNode::Custom { ty, attrs, id } => {
                // 宿主在描述文件里给这个控件声明了权限，而插件没有：画
                // 占位，不进渲染器
                if let Some(reason) = self.custom_node_denied(plugin_id, ty) {
                    return crate::render::custom_placeholder(ty, &reason, theme);
                }
                // 宿主私有控件（roadmap §4.1）：查注册表分流。先克隆 Arc
                // 再动 window/cx，避免持有 &self 的同时拆借参数。
                match self.node_renderers.get(ty).cloned() {
                    Some(renderer) => {
                        let panel = sink.panel.clone();
                        let mut ctx = NodeCtx {
                            attrs,
                            id: id.as_deref(),
                            panel: &panel,
                            window,
                            cx,
                            emit: crate::render::NodeEmit::new(&panel, sink),
                        };
                        match renderer(&mut ctx) {
                            Some(el) => el,
                            // 注册表认识这个名字但渲染器拒渲染：与「未注册」
                            // 区分文案，插件作者不用猜是哪边的锅
                            None => {
                                crate::render::custom_placeholder(ty, "宿主渲染器拒绝渲染", theme)
                            }
                        }
                    }
                    None => crate::render::custom_placeholder(ty, "未在宿主注册", theme),
                }
            }
            other => {
                let mut nav = crate::render::NavRegistry {
                    items: &self.nav_sink,
                    focus: &self.nav_focus,
                    zone,
                    focused_bounds: Some(self.focused_item_bounds.clone()),
                };
                render_node(other, sink, theme, &mut nav, nav_cols)
            }
        }
    }

    /// 发布本帧导航登记表（nav_sink → nav_items）。dock 渲染结尾与宿主
    /// 自渲染插件树（如平铺页面）各自调用——谁渲染谁发布。
    pub fn publish_nav_items(&mut self) {
        self.nav_items = self.nav_sink.take();
        self.refresh_surface_nav();
    }

    /// 渲染一个单独重绘的界面：这一次登记的可聚焦控件收进界面自己的导航表
    /// `nav`，不进宿主本帧的表，渲染完由桥并进 [`Self::nav_items`] 的末尾。
    /// 界面不再显示（页签切走、离开排布）时调 [`Self::hide_surface`]。
    pub fn render_surface<V: UiEventTarget>(
        &mut self,
        surface: &str,
        nav: Rc<std::cell::RefCell<Vec<crate::render::NavItem>>>,
        window: &mut Window,
        cx: &mut Context<V>,
        render: impl FnOnce(&mut Self, &mut Window, &mut Context<V>) -> gpui_kit::AnyElement,
    ) -> gpui_kit::AnyElement {
        let frame = std::mem::replace(&mut self.nav_sink, Rc::clone(&nav));
        let content = render(self, window, cx);
        self.nav_sink = frame;
        self.set_surface_nav(surface, nav.borrow_mut().drain(..).collect());
        content
    }

    /// 一个单独重绘的界面最近一帧登记的条目。空表 = 它现在不显示。
    /// 界面按头一回交条目的先后排，重交不改位置。
    pub fn set_surface_nav(&mut self, surface: &str, items: Vec<crate::render::NavItem>) {
        let at = self.surface_nav.iter().position(|(key, _)| key == surface);
        match (at, items.is_empty()) {
            (Some(at), true) => {
                self.surface_nav.remove(at);
            }
            // 宿主每帧重交一遍的条目没变就不重算
            (Some(at), false) if self.surface_nav[at].1 == items => {}
            (Some(at), false) => self.surface_nav[at].1 = items,
            (None, false) => self.surface_nav.push((surface.to_string(), items)),
            (None, true) => {}
        }
        self.refresh_surface_nav();
    }

    /// 界面不显示了：摘掉它的导航条目。
    pub fn hide_surface(&mut self, surface: &str) {
        self.set_surface_nav(surface, Vec::new());
    }

    /// 单独重绘的界面暂时不进导航表：宿主盖了一层自己发布导航表的整页
    /// （插件 Page）或者不再显示这些界面的时候用，免得光标走出整页。
    /// 各界面的条目留着，[`Self::show_surfaces`] 放回来。
    pub fn hide_surfaces(&mut self) {
        if !self.surfaces_shown {
            return;
        }
        self.surfaces_shown = false;
        self.refresh_surface_nav();
    }

    pub fn show_surfaces(&mut self) {
        if self.surfaces_shown {
            return;
        }
        self.surfaces_shown = true;
        self.nav_items.clear();
        self.surface_nav_len = 0;
        self.refresh_surface_nav();
    }

    /// 界面的条目总排在表尾：宿主在发布之后并进表头的条目（anyemu 库视图）
    /// 原样保留。界面之间：宿主的内容（`HostPanel`，界面名以 `host` 起头）
    /// 排最前，其余按所在区域（左、中、右、下，同手柄从左到右、从上到下
    /// 走的次序）；同一区域里停靠区自己的部件（界面名以 `dock` 起头）排在
    /// 面板前面，其余按头一回交条目的先后。
    fn refresh_surface_nav(&mut self) {
        self.surface_nav.sort_by_key(|(key, items)| {
            let lead = match key.split_once('\0') {
                Some(("host", _)) => 0,
                Some(("dock", _)) => 1,
                _ => 2,
            };
            (
                usize::from(lead != 0),
                zone_rank(items.first().and_then(|item| item.zone.as_deref())),
                lead,
            )
        });
        let own = self.nav_items.len().saturating_sub(self.surface_nav_len);
        self.nav_items.truncate(own);
        if self.surfaces_shown {
            for (_, items) in &self.surface_nav {
                self.nav_items.extend(items.iter().cloned());
            }
        }
        self.surface_nav_len = self.nav_items.len() - own;
    }

    /// 帧内摘走自 `start` 起新登记的导航条目（宿主自管树的收集通道）。
    /// 为什么存在：render_docked 开头会 clear sink、结尾只发布 dock 自己
    /// 的条目——插件库视图（render_plain_tree publish=false）的条目若留
    /// 在 sink 里会被冲掉。宿主在渲染视图树前后各记一次位置，把视图条目
    /// 摘进自己的缓冲、dock 发布后再并回 nav_items 表头（anyemu
    /// PluginCenter::render_library_view / GameView 库分支）。
    pub fn nav_sink_len(&self) -> usize {
        self.nav_sink.borrow().len()
    }

    pub fn drain_nav_sink_from(&mut self, start: usize) -> Vec<crate::render::NavItem> {
        let mut sink = self.nav_sink.borrow_mut();
        let start = start.min(sink.len());
        sink.split_off(start)
    }

    /// 取走本帧聚焦条目的绘制 bounds（(panel, 窗口绝对坐标 bounds)）。
    /// 宿主滚动跟随用：与自己的滚动视口 bounds 比较，越界即调 offset。
    pub fn take_focused_item_bounds(
        &mut self,
    ) -> Option<(String, String, gpui_kit::Bounds<gpui_kit::Pixels>)> {
        self.focused_item_bounds.borrow_mut().take()
    }

    /// 插件卸载/禁用时清掉其控件实体、滚动状态与事件订阅。订阅必须
    /// 随插件移除：闭包持有旧 Input/Slider 实体的强引用，留着会让
    /// 反复装卸插件的会话持续泄漏实体。
    pub fn forget_plugin(&mut self, plugin_id: &str) {
        self.surface_owners.retain(|_, owner| owner != plugin_id);
        self.noticed.retain(|key| !key.starts_with(plugin_id));
        let prefix = format!("{plugin_id}\0");
        self.surface_nav
            .retain(|(key, _)| !key.starts_with(&prefix));
        self.refresh_surface_nav();
        let keys: Vec<(String, String)> = self
            .inputs
            .keys()
            .chain(self.sliders.keys())
            .chain(self.textareas.keys())
            .filter(|(p, _)| p == plugin_id)
            .cloned()
            .collect();
        for k in keys {
            self.inputs.remove(&k);
            self.sliders.remove(&k);
            self.textareas.remove(&k);
            self.input_tree_values.remove(&k);
            self.textarea_tree_values.remove(&k);
            // drop Subscription 即退订并释放闭包持有的实体引用。
            self.subs
                .remove(&("input".into(), k.0.clone(), k.1.clone()));
            self.subs
                .remove(&("slider".into(), k.0.clone(), k.1.clone()));
            self.subs
                .remove(&("textarea".into(), k.0.clone(), k.1.clone()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `__page` 魔法键解析（P2）：整数取相对增量；缺失/非对象/非数字/
    /// 浮点一律 None——事件照走 ui_event hook，不做静默换页。
    #[test]
    fn library_view_page_delta_parses_relative_int_only() {
        let ev = |data: Option<serde_json::Value>| UiEvent {
            panel: "arcade".into(),
            control: "next".into(),
            kind: UiEventKind::Click,
            data,
        };
        // 相对 ±1
        assert_eq!(
            UiBridge::library_view_page_delta(&ev(Some(serde_json::json!({ "__page": 1 })))),
            Some(1)
        );
        assert_eq!(
            UiBridge::library_view_page_delta(&ev(Some(serde_json::json!({ "__page": -1 })))),
            Some(-1)
        );
        // data 可与其他业务键并存
        assert_eq!(
            UiBridge::library_view_page_delta(&ev(Some(serde_json::json!(
                { "__page": 1, "path": "/games/a.zip" }
            )))),
            Some(1)
        );
        // 无 data / 非 __page 键 / 非数字 / 浮点 → None
        assert_eq!(UiBridge::library_view_page_delta(&ev(None)), None);
        assert_eq!(
            UiBridge::library_view_page_delta(&ev(Some(serde_json::json!({ "go": 1 })))),
            None
        );
        assert_eq!(
            UiBridge::library_view_page_delta(&ev(Some(serde_json::json!(
                { "__page": "next" }
            )))),
            None
        );
        assert_eq!(
            UiBridge::library_view_page_delta(&ev(Some(serde_json::json!({ "__page": 1.5 })))),
            None
        );
    }

    fn image_tree(paths: &[&str]) -> UiNode {
        parse_tree(&serde_json::json!({
            "type": "tabs", "id": "t",
            "tabs": [{ "label": "a", "children": paths
                .iter()
                .map(|path| serde_json::json!({ "type": "image", "path": path }))
                .collect::<Vec<_>>() }]
        }))
        .unwrap()
    }

    fn image_paths(tree: &UiNode) -> Vec<String> {
        let mut paths = Vec::new();
        crate::tree::map_images(&mut tree.clone(), &mut |path| {
            paths.push(path.to_string());
            String::new()
        });
        paths
    }

    /// 渲染前的图片校验：沙箱内的改成规范化绝对路径，沙箱外且没放行的
    /// 清空路径；同一条拒绝只告警一次。
    #[test]
    fn images_outside_the_sandbox_and_roots_are_cleared() {
        let tmp = std::env::temp_dir().join(format!(
            "pluginkit-gpui-images-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let own = tmp.join("files/p/cover.png");
        let cover = tmp.join("covers/cover.png");
        let secret = tmp.join("secret.png");
        for path in [&own, &cover, &secret] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"png").unwrap();
        }
        let host = PluginHost::new(Default::default(), Default::default());
        host.load_source(
            "id = \"p\"\nname = \"p\"\npermissions = []\n",
            "fn plugin_init() {}",
        )
        .unwrap();
        host.set_files_root(Some(tmp.join("files")));
        host.set_image_roots(vec![tmp.join("covers")]);
        let mut bridge = UiBridge::new(host, Theme::default());

        let mut tree = image_tree(&[
            "cover.png",
            "../q/cover.png",
            &cover.to_string_lossy(),
            &secret.to_string_lossy(),
        ]);
        for _ in 0..3 {
            bridge.vet_images("p", &mut tree);
        }
        let paths = image_paths(&tree);
        assert_eq!(paths[0], own.canonicalize().unwrap().to_string_lossy());
        assert_eq!(paths[1], "");
        assert_eq!(paths[2], cover.canonicalize().unwrap().to_string_lossy());
        assert_eq!(paths[3], "");
        let warnings = bridge
            .host
            .drain_logs()
            .into_iter()
            .filter(|entry| {
                entry.level == pluginkit::LogLevel::Warn && entry.message.starts_with("图片")
            })
            .count();
        assert_eq!(warnings, 2, "两条被拒的路径各告警一次，不随帧数增长");
        assert!(!has_images(&image_tree(&[])), "没有图片的树不触发复制");

        std::fs::remove_dir_all(&tmp).ok();
    }

    /// 宿主描述文件给 `x_*` 控件声明了权限：插件没有（清单没申请，或授权集
    /// 没给）就画占位；没声明权限的控件照常渲染。
    #[test]
    fn custom_node_needs_its_declared_permission() {
        let host = PluginHost::new(Default::default(), Default::default());
        for (id, permissions) in [("a", "[]"), ("b", r#"["chrome"]"#)] {
            host.load_source(
                &format!("id = \"{id}\"\nname = \"{id}\"\npermissions = {permissions}\n"),
                "fn plugin_init() {}",
            )
            .unwrap();
        }
        host.install_host_descriptor(
            &pluginkit::HostDescriptor::parse(
                "[[ui_nodes]]\ntype = \"x_game_canvas\"\npermission = \"chrome\"\n\
                 [[ui_nodes]]\ntype = \"x_free\"\n",
            )
            .unwrap(),
        );
        let mut bridge = UiBridge::new(host, Theme::default());

        for plugin in ["a", "b"] {
            assert!(bridge.custom_node_denied(plugin, "x_free").is_none());
            assert!(bridge.custom_node_denied(plugin, "x_undeclared").is_none());
        }
        assert!(bridge.custom_node_denied("b", "x_game_canvas").is_none());
        for _ in 0..3 {
            assert_eq!(
                bridge.custom_node_denied("a", "x_game_canvas").as_deref(),
                Some(r#"需要 "chrome" 权限"#)
            );
        }
        let warnings = bridge
            .host
            .take_logs()
            .into_iter()
            .filter(|entry| entry.message.contains("x_game_canvas"))
            .count();
        assert_eq!(warnings, 1, "同一插件同一控件只告警一次");

        // 清单申请了、但授权集没给：同样拒绝
        bridge
            .host
            .set_plugin_grants("b", Some(Default::default()))
            .unwrap();
        assert!(bridge.custom_node_denied("b", "x_game_canvas").is_some());
    }

    /// 两个插件都订阅 `ui_event` / `modal_closed`，各自记下收到的事件。
    fn two_plugin_host() -> PluginHost {
        let host = PluginHost::new(
            pluginkit::SandboxPolicy::default(),
            pluginkit::BreakerConfig::default(),
        );
        for id in ["a", "b"] {
            host.load_source(
                &format!(
                    "id = \"{id}\"\nname = \"{id}\"\npermissions = [\"hooks\", \"storage\"]\n"
                ),
                r#"
fn plugin_init() {
    register_hook("ui_event", "on_ui_event");
    register_hook("modal_closed", "on_closed");
}
fn on_ui_event(ev) { storage_set("ui", `${ev.panel}:${ev.control}`); }
fn on_closed(ev) { storage_set("closed", ev.modal); }
fn ui() { storage_get_or("ui", "none"); }
fn closed() { storage_get_or("closed", "none"); }
"#,
            )
            .unwrap();
        }
        host
    }

    fn seen(bridge: &UiBridge, plugin: &str, fn_name: &str) -> serde_json::Value {
        bridge.host.call_plugin_fn(plugin, fn_name, &[]).unwrap()
    }

    #[test]
    fn ui_event_reaches_only_the_owning_plugin() {
        let host = two_plugin_host();
        let mut bridge = UiBridge::new(host, Theme::default());
        bridge.track_surface("panel-a", "a");
        let ev = UiEvent {
            panel: "panel-a".into(),
            control: "go".into(),
            kind: UiEventKind::Click,
            data: None,
        };
        let outcomes = bridge.deliver_ui_event("panel-a", serde_json::to_value(&ev).unwrap());
        assert_eq!(outcomes.len(), 1);
        assert_eq!(outcomes[0].plugin_id, "a");
        assert_eq!(seen(&bridge, "a", "ui"), serde_json::json!("panel-a:go"));
        assert_eq!(seen(&bridge, "b", "ui"), serde_json::json!("none"));
    }

    #[test]
    fn ui_event_for_unknown_surface_is_dropped() {
        let host = two_plugin_host();
        let bridge = UiBridge::new(host, Theme::default());
        assert!(
            bridge
                .deliver_ui_event("never-rendered", serde_json::Value::Null)
                .is_empty()
        );
        assert_eq!(seen(&bridge, "a", "ui"), serde_json::json!("none"));
        assert_eq!(seen(&bridge, "b", "ui"), serde_json::json!("none"));
    }

    /// 单独重绘的界面：条目排在帧表之后，界面不显示了就摘掉，插件卸载时
    /// 一并清掉；宿主并进表头的条目不受重算影响。
    #[test]
    fn surface_nav_follows_the_frame_table() {
        let host = PluginHost::new(Default::default(), Default::default());
        let mut bridge = UiBridge::new(host, Theme::default());
        let item = |panel: &str, zone: Option<&str>| crate::render::NavItem {
            panel: panel.into(),
            control: "c".into(),
            zone: zone.map(str::to_string),
            activate: crate::render::NavActivate::Click,
            data: None,
            nav_cols: None,
        };
        let panels = |bridge: &UiBridge| {
            bridge
                .nav_items
                .iter()
                .map(|item| item.panel.clone())
                .collect::<Vec<_>>()
        };

        bridge.nav_sink.borrow_mut().push(item("frame", None));
        bridge.publish_nav_items();
        // 宿主的内容排最前（哪怕它在中间的页签组里、后交进来）；其余按区域：
        // 左、中、右、下；同一区域里停靠区自己的部件排在面板前面
        bridge.set_surface_nav("a\0p", vec![item("a", Some("left"))]);
        bridge.set_surface_nav("b\0q", vec![item("b", Some("right"))]);
        bridge.set_surface_nav("d\0b", vec![item("d", Some("bottom"))]);
        bridge.set_surface_nav("dock\0left", vec![item("dock", Some("left"))]);
        bridge.set_surface_nav("host\0c", vec![item("c", None)]);
        assert_eq!(panels(&bridge), ["frame", "c", "dock", "a", "b", "d"]);

        // 同一区域里重交条目不改位置
        bridge.set_surface_nav("a2\0p", vec![item("a2", Some("left"))]);
        bridge.set_surface_nav("a\0p", vec![item("a", Some("left"))]);
        assert_eq!(panels(&bridge), ["frame", "c", "dock", "a", "a2", "b", "d"]);
        // 面板被拖到了另一条区域：跟着挪
        bridge.set_surface_nav("a\0p", vec![item("a", Some("bottom"))]);
        assert_eq!(panels(&bridge), ["frame", "c", "dock", "a2", "b", "a", "d"]);

        // 整页盖上来：界面的条目先收起来，还收着的时候交进来的也先留着
        bridge.hide_surfaces();
        assert_eq!(panels(&bridge), ["frame"]);
        bridge.set_surface_nav("dock\0left", Vec::new());
        bridge.set_surface_nav("e\0p", vec![item("e", Some("left"))]);
        assert_eq!(panels(&bridge), ["frame"]);
        bridge.nav_items.insert(0, item("page", None));
        bridge.show_surfaces();
        assert_eq!(
            panels(&bridge),
            ["c", "a2", "e", "b", "a", "d"],
            "放回来的时候，收着期间整页用的条目清掉"
        );

        // 宿主在发布之后并进表头的条目：界面重算表尾时原样保留
        bridge.nav_items.insert(0, item("host", None));
        bridge.set_surface_nav("a\0p", Vec::new());
        assert_eq!(panels(&bridge), ["host", "c", "a2", "e", "b", "d"]);
        bridge.hide_surface("never-rendered");
        assert_eq!(panels(&bridge), ["host", "c", "a2", "e", "b", "d"]);

        bridge.forget_plugin("b");
        assert_eq!(panels(&bridge), ["host", "c", "a2", "e", "d"]);
        bridge.publish_nav_items();
        assert_eq!(panels(&bridge), ["c", "a2", "e", "d"]);
    }

    #[test]
    fn forget_plugin_clears_surface_ownership() {
        let host = two_plugin_host();
        let mut bridge = UiBridge::new(host, Theme::default());
        bridge.track_surface("panel-a", "a");
        bridge.forget_plugin("a");
        assert!(
            bridge
                .deliver_ui_event("panel-a", serde_json::Value::Null)
                .is_empty()
        );
        assert_eq!(seen(&bridge, "a", "ui"), serde_json::json!("none"));
    }

    /// modal 没经桥渲染过也能关：归属查注册表，`modal_closed` 只回投给
    /// 声明它的插件。
    #[test]
    fn modal_closed_reaches_only_the_declaring_plugin() {
        let host = two_plugin_host();
        host.load_source(
            "id = \"m\"\nname = \"m\"\npermissions = [\"modal\", \"hooks\", \"storage\"]\n",
            r#"
fn plugin_init() {
    register_modal("settings", "设置", "open");
    register_hook("modal_closed", "on_closed");
}
fn open() { #{} }
fn on_closed(ev) { storage_set("closed", ev.modal); }
fn closed() { storage_get_or("closed", "none"); }
"#,
        )
        .unwrap();
        let mut bridge = UiBridge::new(host, Theme::default());
        assert!(bridge.open_modal("settings"));
        assert_eq!(bridge.close_modal(None).as_deref(), Some("settings"));
        assert_eq!(seen(&bridge, "m", "closed"), serde_json::json!("settings"));
        assert_eq!(seen(&bridge, "a", "closed"), serde_json::json!("none"));
        assert_eq!(seen(&bridge, "b", "closed"), serde_json::json!("none"));
    }
}
