//! 控件事件回环集成测试（gpui 无头测试窗口 + 真实鼠标事件注入）。
//!
//! 覆盖三块纯单测够不着的路径：
//! - item 点击 → Click 事件带 data 回投（全链路：绘制 → 命中 → on_click
//!   → sink → UiEventTarget）；
//! - item 渲染期进导航表且 data 同行携带（手柄 confirm 同载荷）；
//! - x_* 节点在无注册表路径画错误占位、不 panic；
//! - 桥的渲染器注册表：命中交给宿主闭包（ctx 携 attrs/id/panel）、
//!   未注册 / 拒渲染走占位分支不 panic。
//!
//! 注：不用 gpui-kit 的 test-support（联动 gpui_platform 需要镜像源尚缺
//! 的 gpui-fast 0.1.14），直接给 gpui-pre 开 test-support，测试工具经
//! gpui_kit 的 glob 重导出使用。

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use gpui_kit::{
    Context, InteractiveElement, IntoElement, Modifiers, MouseButton, ParentElement, Render,
    Styled, TestAppContext, VisualContext, VisualTestContext, Window, div, point, px,
};
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};
use pluginkit_gpui::NavActivate;
use pluginkit_gpui::render::{NavRegistry, Sink, UiEventTarget, render_node};
use pluginkit_gpui::{NavItem, NodeCtx, Theme, UiBridge, UiEvent, UiEventKind, UiNode};
use serde_json::{Value, json};

/// 测试主题 = 迁移前渲染层字面量（Theme::default，见 theme.rs 对照表测试）。
static THEME: std::sync::LazyLock<Theme> = std::sync::LazyLock::new(Theme::default);

type EventLog = Rc<RefCell<Vec<UiEvent>>>;
/// 渲染器 ctx 三元组记录缓冲：(ty, id, panel)。
type RendererCalls = Rc<RefCell<Vec<(String, Option<String>, String)>>>;

/// 探针视图：渲染给定树 + 作 sink 事件落点（事件记进共享缓冲）。
/// 树必须是视图自身 render 的产物——鼠标事件命中测试挂在视图帧上，
/// ad-hoc 画出来的元素树派发点击时拿不到所属视图（gpui 断言会炸）。
struct ProbeView {
    tree: UiNode,
    events: EventLog,
    nav_log: Rc<RefCell<Vec<NavItem>>>,
}

impl Render for ProbeView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // 每帧重建导航表（与桥 publish_nav_items 同语义，防跨帧累积）
        self.nav_log.borrow_mut().clear();
        let sink = Sink::new("probe", &cx.entity());
        let mut nav = NavRegistry {
            items: &self.nav_log,
            focus: &None,
            zone: None,
            focused_bounds: None,
        };
        div()
            .size_full()
            .debug_selector(|| "probe-wrap".to_string())
            .child(render_node(&self.tree, &sink, &THEME, &mut nav, None))
    }
}

impl UiEventTarget for ProbeView {
    fn on_ui_event(&mut self, ev: UiEvent, _cx: &mut Context<Self>) {
        self.events.borrow_mut().push(ev);
    }
}

/// 带桥的探针视图：测试里手动调 render_panel（完整链路：open_fn → 解析
/// → 注册表 → 渲染），Render 只是 trait 要求的空壳。
struct BridgeProbe {
    bridge: UiBridge,
}

impl Render for BridgeProbe {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

impl UiEventTarget for BridgeProbe {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        // 一行接内建事件泵（与 plugin_demo 迁移后的宿主实现同款）
        self.bridge.dispatch_standard(ev, cx);
    }
}

/// 开一个探针窗口画树，注入一次真实鼠标点击，返回导航登记表快照。
/// 视图自身 render 产树（命中测试需要挂在根视图帧上），绘制用
/// window.draw（渲染整帧根视图），点击点取包装框中心，不猜布局。
fn probe_click(
    cx: &mut TestAppContext,
    events: EventLog,
    tree: UiNode,
) -> Rc<RefCell<Vec<NavItem>>> {
    probe_click_on(cx, events, tree, None)
}

/// `hit` 为 Some 时点该 debug_selector 元素的中心（如 "ui-item-cart-1"）；
/// None 时点包装框左上偏内（树根即整行控件的场景）。
fn probe_click_on(
    cx: &mut TestAppContext,
    events: EventLog,
    tree: UiNode,
    hit: Option<&'static str>,
) -> Rc<RefCell<Vec<NavItem>>> {
    let nav_log: Rc<RefCell<Vec<NavItem>>> = Rc::new(RefCell::new(Vec::new()));
    let handle = cx.add_window(|_, _| ProbeView {
        tree,
        events,
        nav_log: nav_log.clone(),
    });
    let mut visual = VisualTestContext::from_window(handle.into(), cx);
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // 点击点：优先按 debug_selector 取目标元素框的中心；否则取包装框
    // 左上偏内（树根即整行控件的场景）。不取包装框中心——size_full 撑满
    // 窗口，中心多半是空白。
    let target = hit
        .and_then(|sel| visual.debug_bounds(sel))
        .unwrap_or_else(|| {
            visual
                .debug_bounds("probe-wrap")
                .expect("绘制后应能取到包装框 bounds")
        });
    let at = if hit.is_some() {
        target.center()
    } else {
        point(target.origin.x + px(10.0), target.origin.y + px(10.0))
    };
    visual.simulate_click(at, Modifiers::none());
    nav_log
}

fn tree_from_json(v: Value) -> UiNode {
    pluginkit_gpui::parse_tree(&v).expect("测试树应合法")
}

/// 只渲染不点击（导航登记表观察用）。
fn probe_render(cx: &mut TestAppContext, tree: UiNode) -> Rc<RefCell<Vec<NavItem>>> {
    let nav_log: Rc<RefCell<Vec<NavItem>>> = Rc::new(RefCell::new(Vec::new()));
    let handle = cx.add_window(|_, _| ProbeView {
        tree,
        events: Rc::new(RefCell::new(Vec::new())),
        nav_log: nav_log.clone(),
    });
    let mut visual = VisualTestContext::from_window(handle.into(), cx);
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    nav_log
}

#[test]
fn grid_children_nav_items_carry_columns() {
    // Grid 渲染自动给子树条目打列数标记（方向键 2D 步进的几何来源，
    // padnav::grid_nav_step 据此算 ±cols）；Grid 外的条目保持 None。
    let mut cx = TestAppContext::single();
    let nav_log = probe_render(
        &mut cx,
        tree_from_json(json!({
            "type": "vstack", "gap": 8, "children": [
                { "type": "grid", "columns": 3, "children": [
                    { "type": "item", "id": "g1", "children": [ { "type": "text", "text": "1" } ] },
                    { "type": "item", "id": "g2", "children": [ { "type": "text", "text": "2" } ] },
                    { "type": "grid", "columns": 2, "children": [
                        { "type": "item", "id": "nested", "children": [ { "type": "text", "text": "嵌套" } ] }
                    ]}
                ]},
                { "type": "item", "id": "flat", "children": [ { "type": "text", "text": "网格外" } ] }
            ]
        })),
    );
    let nav = nav_log.borrow();
    let cols_of = |control: &str| {
        nav.iter()
            .find(|i| i.control == control)
            .map(|i| i.nav_cols)
            .unwrap_or_else(|| panic!("{control} 应在导航表: {nav:?}"))
    };
    assert_eq!(cols_of("g1"), Some(3), "Grid 直接子条目继承列数");
    assert_eq!(cols_of("g2"), Some(3));
    assert_eq!(cols_of("nested"), Some(2), "最近 Grid 祖先优先");
    assert_eq!(cols_of("flat"), None, "Grid 外不打标");
}

#[test]
fn item_click_emits_click_with_data() {
    let mut cx = TestAppContext::single();
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let nav_log = probe_click_on(
        &mut cx,
        events.clone(),
        tree_from_json(json!({
            "type": "vstack", "gap": 8, "children": [
                { "type": "text", "text": "列表" },
                { "type": "item", "id": "cart-1", "data": { "rom": "mario.nes" },
                  "children": [ { "type": "text", "text": "超级马里奥" } ] },
            ]
        })),
        Some("ui-item-cart-1"),
    );
    let nav = nav_log.borrow();
    // 渲染期导航登记：item 进表且 data 同行携带（手柄 confirm 同载荷）
    assert_eq!(nav.len(), 1, "text 不进导航表，item 进：{nav:?}");
    assert_eq!(nav[0].panel, "probe");
    assert_eq!(nav[0].control, "cart-1");
    assert_eq!(nav[0].data.as_ref(), Some(&json!({ "rom": "mario.nes" })));
    // 真实鼠标点击 → Click 事件带 data 回投
    let got = events.borrow();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].panel, "probe");
    assert_eq!(got[0].control, "cart-1");
    assert!(matches!(got[0].kind, UiEventKind::Click));
    assert_eq!(got[0].data.as_ref(), Some(&json!({ "rom": "mario.nes" })));
}

#[test]
fn item_without_data_emits_no_data_key() {
    let mut cx = TestAppContext::single();
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    probe_click(
        &mut cx,
        events.clone(),
        tree_from_json(json!({
            "type": "item", "id": "plain",
            "children": [ { "type": "text", "text": "无 data 条目" } ]
        })),
    );
    let got = events.borrow();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].control, "plain");
    assert!(
        got[0].data.is_none(),
        "无 data 时整键省略（与 button 同契约）"
    );
}

#[test]
fn fit_item_in_wrap_hstack_clicks_and_registers() {
    // v1.4 布局属性组合回归：自然宽 item（fit）在 wrap hstack 里——
    // modern-launcher 平台筛选行的形态。fit 改动把 w_full 从构建链挪到
    // 条件追加，这里钉住两件事不回归：真实鼠标命中（点击 → Click 回投）
    // 与导航登记（手柄 confirm 同载荷）。
    let mut cx = TestAppContext::single();
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let nav_log = probe_click_on(
        &mut cx,
        events.clone(),
        tree_from_json(json!({
            "type": "hstack", "wrap": true, "gap": 6, "children": [
                { "type": "item", "id": "filter-all", "fit": true,
                  "data": { "__filter": "" },
                  "children": [ { "type": "chip", "text": "全部 90" } ] },
                { "type": "item", "id": "filter-nes", "fit": true,
                  "data": { "__filter": "nes" },
                  "children": [ { "type": "chip", "text": "NES / FC 5", "tone": "accent" } ] },
            ]
        })),
        Some("ui-item-filter-nes"),
    );
    let nav = nav_log.borrow();
    assert_eq!(nav.len(), 2, "两个 fit item 都进导航表: {nav:?}");
    assert_eq!(nav[1].control, "filter-nes");
    assert_eq!(nav[1].data.as_ref(), Some(&json!({ "__filter": "nes" })));
    let got = events.borrow();
    assert_eq!(got.len(), 1, "点 fit item 中心应命中并回投: {got:?}");
    assert_eq!(got[0].control, "filter-nes");
    assert_eq!(got[0].data.as_ref(), Some(&json!({ "__filter": "nes" })));
}

#[test]
fn custom_node_without_registry_renders_placeholder_without_panic() {
    let mut cx = TestAppContext::single();
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let nav_log = probe_click(
        &mut cx,
        events.clone(),
        tree_from_json(json!({
            "type": "x_missing_screen", "id": "s1", "rom": "mario.nes"
        })),
    );
    let nav = nav_log.borrow();
    // 关键断言：绘制完成即未 panic（解析层不拒绝 x_，渲染层画占位兜底）；
    // 占位是装饰性兜底，不产生事件、不进导航表。
    assert!(nav.is_empty());
    assert!(events.borrow().is_empty());
}

/// 内建事件泵（roadmap §4.3）：OpenModal 拦截开栈、`__close` 拦截关栈、
/// 关闭时自动回投 `modal_closed` 钩子（插件 storage 里落痕验证）。
#[test]
fn dispatch_standard_pump_handles_modal_lifecycle() {
    let manifest = "id = \"pump-demo\"
name = \"pump demo\"
version = \"0.1.0\"
api_version = 1
entry = \"main.rhai\"
permissions = [\"panel\", \"hooks\", \"modal\", \"storage\"]
";
    let script = "fn plugin_init() {
    register_panel(\"main\", \"render\", \"right\");
    register_modal(\"settings\", \"设置\", \"render_settings\");
    register_hook(\"modal_closed\", \"on_modal_closed\");
    storage_set(\"closed\", 0);
}
fn render() {
    #{ type: \"text\", text: \"主面板\" }
}
fn render_settings() {
    #{
        type: \"vstack\", gap: 8, children: [
            #{ type: \"text\", text: \"modal 内容\" },
            #{ type: \"button\", id: \"__close\", label: \"完成\" },
        ],
    }
}
fn on_modal_closed(res) {
    storage_set(\"closed\", storage_get(\"closed\") + 1);
}
";
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(manifest, script).expect("加载测试插件");
    let bridge = UiBridge::new(host, Theme::default());

    let mut cx = TestAppContext::single();
    {
        let visual = cx.add_empty_window();
        let view_entity = visual.new_window_entity(|_, _| BridgeProbe { bridge });
        visual.update_window_entity(&view_entity, |view, _window, cx| {
            let ev = |control: &str, kind: UiEventKind| UiEvent {
                panel: "settings".to_string(),
                control: control.to_string(),
                kind,
                data: None,
            };
            // OpenModal → 拦截开栈（不转投 ui_event 钩子）
            view.on_ui_event(
                ev(
                    "open-settings",
                    UiEventKind::OpenModal("settings".to_string()),
                ),
                cx,
            );
            assert_eq!(view.bridge.open_modals(), ["settings"]);
            // 重复 OpenModal：去重不开两次
            view.on_ui_event(
                ev(
                    "open-settings",
                    UiEventKind::OpenModal("settings".to_string()),
                ),
                cx,
            );
            assert_eq!(view.bridge.open_modals(), ["settings"]);
            // modal 树里的 `__close` 点击 → 拦截关栈 + 自动 modal_closed 钩子
            view.on_ui_event(ev("__close", UiEventKind::Click), cx);
            assert!(view.bridge.open_modals().is_empty());
            // 插件的 on_modal_closed 已把 storage.closed 推到 1（钩子被
            // 泵自动回投，宿主无需手写 call_hook 样板）
            let closed = view
                .bridge
                .host
                .storage_snapshot()
                .into_iter()
                .find(|((_, k), _)| k == "closed")
                .map(|(_, v)| v)
                .expect("storage.closed 应存在");
            assert_eq!(closed, serde_json::json!(1), "modal_closed 钩子应回投一次");
        });
    }
}

/// `ui_event` 定向投递走完整桥路径：两个插件的面板经 render_panel 渲染后，
/// a 面板的事件经 dispatch_standard 只有 a 的钩子收到。
#[test]
fn dispatch_standard_delivers_ui_event_to_owning_plugin_only() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    for id in ["pa", "pb"] {
        host.load_source(
            &format!(
                "id = \"{id}\"\nname = \"{id}\"\npermissions = [\"panel\", \"hooks\", \"storage\"]\n"
            ),
            &format!(
                r#"
fn plugin_init() {{
    register_panel("{id}-main", "render", "right");
    register_hook("ui_event", "on_ui_event");
}}
fn render() {{ #{{ type: "text", text: "面板" }} }}
fn on_ui_event(ev) {{ storage_set("seen", `${{ev.panel}}:${{ev.control}}`); }}
fn seen() {{ storage_get_or("seen", "none"); }}
"#
            ),
        )
        .expect("加载测试插件");
    }
    let bridge = UiBridge::new(host, Theme::default());

    let mut cx = TestAppContext::single();
    {
        let visual = cx.add_empty_window();
        let view_entity = visual.new_window_entity(|_, _| BridgeProbe { bridge });
        visual.update_window_entity(&view_entity, |view, window, cx| {
            let panels: Vec<_> = view.bridge.panels();
            assert_eq!(panels.len(), 2);
            for panel in &panels {
                let _ = view.bridge.render_panel(panel, "right", window, cx);
            }
            view.on_ui_event(
                UiEvent {
                    panel: "pa-main".into(),
                    control: "go".into(),
                    kind: UiEventKind::Click,
                    data: None,
                },
                cx,
            );
            let seen = |plugin: &str| {
                view.bridge
                    .host
                    .call_plugin_fn(plugin, "seen", &[])
                    .unwrap()
            };
            assert_eq!(seen("pa"), json!("pa-main:go"));
            assert_eq!(seen("pb"), json!("none"), "pb 不该收到 pa 面板的事件");
        });
    }
}

/// 完整桥路径：内联加载一个只用 x_* 节点的插件，验证注册表命中交给
/// 宿主闭包（ctx 携全量 attrs / id / panel）、未注册与拒渲染走占位分支。
/// allow：NodeRenderer 刻意不要求 Send+Sync（宿主闭包捕获 gpui Rc 实体
/// 是常态，见 NodeRenderer 文档），测试里捕获 Rc 缓冲必然触发该 lint。
#[test]
#[allow(clippy::arc_with_non_send_sync)]
fn bridge_node_renderer_registry_routes_x_nodes() {
    let manifest = "\
id = \"x-demo\"
name = \"x demo\"
version = \"0.1.0\"
api_version = 1
entry = \"main.rhai\"
permissions = [\"panel\", \"hooks\"]
";
    let script = "\
fn plugin_init() {
    register_panel(\"main\", \"render\", \"right\");
}
fn render() {
    #{
        type: \"vstack\", gap: 8, children: [
            #{ type: \"x_badge\", id: \"b1\", label: \"徽章\", data: #{ n: 1 } },
            #{ type: \"x_ghost\", id: \"g1\" },
            #{ type: \"x_noop\", id: \"n1\" },
        ],
    }
}
";
    // (ty, id, panel)：宿主渲染器收到的 ctx 三元组记录
    let calls: RendererCalls = Rc::new(RefCell::new(Vec::new()));
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(manifest, script).expect("加载测试插件");
    let mut bridge = UiBridge::new(host, Theme::default());
    let calls2 = calls.clone();
    bridge.set_node_renderer(
        "x_badge",
        Arc::new(move |ctx: &mut NodeCtx<'_>| {
            calls2.borrow_mut().push((
                ctx.attrs["type"].as_str().unwrap_or("").to_string(),
                ctx.id.map(str::to_string),
                ctx.panel.to_string(),
            ));
            // 返回带 id 的元素：真实宿主渲染器会拿 window/cx 画私有内容，
            // 这里只验证 ctx 数据与「Some = 接管渲染」分支
            Some(div().id("host-badge").child("badge").into_any_element())
        }),
    );
    // 「注册了但拒渲染」：应走占位分支而非 panic
    bridge.set_node_renderer("x_noop", Arc::new(|_ctx: &mut NodeCtx<'_>| None));
    let bridge = bridge;

    let mut cx = TestAppContext::single();
    {
        let visual = cx.add_empty_window();
        let view_entity = visual.new_window_entity(|_, _| BridgeProbe { bridge });
        // 手动跑一遍 render_panel（完整链路）
        visual.update_window_entity(&view_entity, |view, window, cx| {
            let panels = view.bridge.panels();
            let panel = panels.first().expect("测试插件应有面板").clone();
            let _el = view.bridge.render_panel(&panel, "right", window, cx);
        });
    }
    let got = calls.borrow();
    assert_eq!(got.len(), 1, "只有注册且接管的 x_badge 进渲染器：{got:?}");
    assert_eq!(got[0].0, "x_badge");
    assert_eq!(got[0].1.as_deref(), Some("b1"));
    assert_eq!(got[0].2, "main");
}

/// 桥路径探针视图：每帧重渲染插件面板（Tabs/TextArea/ChipRow 由桥接管，
/// 纯 render_node 画不出来），事件经 dispatch_standard 泵 + 记录。
/// 树必须是视图自身 render 的产物——命中测试挂在视图帧上（同 ProbeView）。
struct BridgePanelProbe {
    bridge: UiBridge,
    events: EventLog,
    /// 每帧导航登记表快照（与 ProbeView.nav_log 同语义）
    nav_log: Rc<RefCell<Vec<NavItem>>>,
}

impl Render for BridgePanelProbe {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let panels = self.bridge.panels();
        let panel = panels.first().expect("测试插件应有面板").clone();
        let el = self.bridge.render_panel(&panel, "right", window, cx);
        self.bridge.publish_nav_items();
        *self.nav_log.borrow_mut() = self.bridge.nav_items.clone();
        div()
            .size_full()
            .debug_selector(|| "probe-wrap".to_string())
            .child(el)
    }
}

impl UiEventTarget for BridgePanelProbe {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        self.bridge.dispatch_standard(ev.clone(), cx);
        self.events.borrow_mut().push(ev);
    }
}

/// 加载一个 render 返回给定描述树 JSON（rhai object map 字面量）的内联
/// 插件，返回带桥的探针窗口。
fn bridge_probe_window(
    cx: &mut TestAppContext,
    tree_rhai: &str,
    events: EventLog,
) -> (VisualTestContext, Rc<RefCell<Vec<NavItem>>>) {
    let manifest = "\
id = \"v13-demo\"
name = \"v1.3 demo\"
version = \"0.1.0\"
api_version = 1
entry = \"main.rhai\"
permissions = [\"panel\"]
";
    let script = format!(
        "\
fn plugin_init() {{
    register_panel(\"main\", \"render\", \"right\");
}}
fn render() {{
    {tree_rhai}
}}
"
    );
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(manifest, &script).expect("加载测试插件");
    let bridge = UiBridge::new(host, Theme::default());
    let nav_log: Rc<RefCell<Vec<NavItem>>> = Rc::new(RefCell::new(Vec::new()));
    let log = nav_log.clone();
    let handle = cx.add_window(move |_, _| BridgePanelProbe {
        bridge,
        events,
        nav_log: log,
    });
    (VisualTestContext::from_window(handle.into(), cx), nav_log)
}

/// tabs（描述树 v1.3）：点击 tab 头 = 本地切换（激活态跨帧保持，树里的
/// active 初值不回写）+ Change(label) 回投（脚本可同步状态）。激活切换
/// 本体用「重绘后非激活 tab 的内容消失」钉住——不依赖桥内私有字段。
#[test]
fn tabs_click_switches_locally_and_emits_change() {
    let mut cx = TestAppContext::single();
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let (mut visual, _nav_log) = bridge_probe_window(
        &mut cx,
        r#"#{ type: "vstack", gap: 8, children: [
            #{ type: "tabs", id: "info", active: 0, tabs: [
                #{ label: "概览", children: [
                    #{ type: "item", id: "only-overview",
                       children: [ #{ type: "text", text: "概览内容" } ] },
                ]},
                #{ label: "日志", children: [
                    #{ type: "text", text: "日志内容" },
                ]},
            ]},
        ] }"#,
        events.clone(),
    );
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // 初始 active=0：概览 tab 的 item 在帧上
    assert!(visual.debug_bounds("ui-item-only-overview").is_some());
    // 点击第 2 个 tab 头
    let bounds = visual
        .debug_bounds("ui-tabs-main-info-1")
        .expect("tab 头应可定位");
    visual.simulate_click(bounds.center(), Modifiers::none());
    // Change(label) 回投（panel=main、control=tabs id）
    let got = events.borrow();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].panel, "main");
    assert_eq!(got[0].control, "info");
    assert!(
        matches!(&got[0].kind, UiEventKind::Change(l) if l == "日志"),
        "应回投 Change(激活 tab 的 label)：{:?}",
        got[0].kind
    );
    drop(got);
    // 本地切换跨帧保持：重绘后概览内容消失（树每帧重发 active: 0 也不回写）
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(
        visual.debug_bounds("ui-item-only-overview").is_none(),
        "切走后原 tab 的内容不应再渲染（树初值不应冲回激活态）"
    );
}

/// 输入类控件的值变化经订阅回投。订阅回调跑在宿主视图自己的更新里，
/// 回投不能再 update 同一个视图——GPUI 报重复租用，宿主进程直接崩。
#[test]
fn typing_in_input_and_text_area_emits_change() {
    let mut cx = TestAppContext::single();
    cx.update(gpui_kit::init);
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let (mut visual, _nav_log) = bridge_probe_window(
        &mut cx,
        r#"#{ type: "vstack", gap: 8, children: [
            #{ type: "input", id: "name", placeholder: "名称" },
            #{ type: "text_area", id: "notes", rows: 3, placeholder: "备注" },
        ] }"#,
        events.clone(),
    );
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    for (selector, typed) in [("ui-input-main-name", "a"), ("ui-textarea-main-notes", "b")] {
        let bounds = visual.debug_bounds(selector).expect("输入控件应可定位");
        visual.simulate_click(bounds.center(), Modifiers::none());
        visual.simulate_input(typed);
    }

    let got = events.borrow();
    let seen: Vec<(&str, &UiEventKind)> =
        got.iter().map(|e| (e.control.as_str(), &e.kind)).collect();
    assert!(
        matches!(
            seen.as_slice(),
            [("name", UiEventKind::Change(a)), ("notes", UiEventKind::Change(b))] if a == "a" && b == "b"
        ),
        "输入一个字符各应回投一次 Change：{got:?}"
    );
    assert!(
        got.iter().all(|e| e.panel == "main" && e.data.is_none()),
        "{got:?}"
    );
}

/// 滑杆拖动回投 Slide，同上走订阅路径。
#[test]
fn dragging_slider_emits_slide() {
    let mut cx = TestAppContext::single();
    cx.update(gpui_kit::init);
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let (mut visual, _nav_log) = bridge_probe_window(
        &mut cx,
        r#"#{ type: "slider", id: "volume", value: 20, min: 0, max: 100 }"#,
        events.clone(),
    );
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    let bounds = visual
        .debug_bounds("ui-slider-main-volume")
        .expect("滑杆应可定位");
    let y = bounds.center().y;
    let start = point(bounds.left() + px(4.0), y);
    visual.simulate_mouse_move(start, None, Modifiers::none());
    visual.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    visual.simulate_mouse_move(bounds.center(), MouseButton::Left, Modifiers::none());
    visual.simulate_mouse_up(bounds.center(), MouseButton::Left, Modifiers::none());

    let got = events.borrow();
    assert!(!got.is_empty(), "拖动滑杆应回投 Slide：{got:?}");
    assert!(
        got.iter().all(|e| {
            e.control == "volume"
                && matches!(&e.kind, UiEventKind::Slide(v) if (0.0..=100.0).contains(v))
        }),
        "{got:?}"
    );
}

/// chip_row（描述树 v1.3）：超出 max_visible 折叠为 +N；点击 +N 本地展开
/// （出现收起 chip、+N 消失），再点收起恢复。全程零 ui_event——折叠/展开
/// 是脚本无感的本地视图态。
#[test]
fn chip_row_folds_expands_and_collapses_locally() {
    let mut cx = TestAppContext::single();
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let (mut visual, _nav_log) = bridge_probe_window(
        &mut cx,
        r#"#{ type: "chip_row", id: "tags", max_visible: 2, children: [
            #{ type: "chip", text: "rpg" },
            #{ type: "chip", text: "act", tone: "accent" },
            #{ type: "chip", text: "sim" },
            #{ type: "chip", text: "puz" },
            #{ type: "chip", text: "adv" },
        ] }"#,
        events.clone(),
    );
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // 折叠态：+N chip 在帧上（5 - 2 = +3）
    assert!(visual.debug_bounds("ui-chiprow-main-tags-more").is_some());
    assert!(visual.debug_bounds("ui-chiprow-main-tags-less").is_none());
    // 点击 +N 本地展开
    let bounds = visual
        .debug_bounds("ui-chiprow-main-tags-more")
        .expect("+N chip 应可定位");
    visual.simulate_click(bounds.center(), Modifiers::none());
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    // 展开态跨帧保持：+N 消失、收起 chip 出现
    assert!(visual.debug_bounds("ui-chiprow-main-tags-more").is_none());
    assert!(visual.debug_bounds("ui-chiprow-main-tags-less").is_some());
    // 再点收起
    let bounds = visual
        .debug_bounds("ui-chiprow-main-tags-less")
        .expect("收起 chip 应可定位");
    visual.simulate_click(bounds.center(), Modifiers::none());
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(visual.debug_bounds("ui-chiprow-main-tags-more").is_some());
    // 全程零 ui_event：折叠/展开是本地视图态，脚本无感
    assert!(events.borrow().is_empty(), "{:?}", events.borrow());
}

/// text_area（描述树 v1.3）：桥路径真渲染多行组件不 panic；三控件都不进
/// 导航表（input 的 confirm 语义已是仅聚焦，多行聚焦交互更复杂；tab 头与
/// +N 折叠是视图态开关——本期手柄导航都不覆盖）。
#[test]
fn v13_controls_render_and_stay_out_of_nav() {
    let mut cx = TestAppContext::single();
    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    // gpui-component 组件渲染读全局 Theme——测试窗口先 init（宿主进程
    // 本来就 init 过，测试环境要手动补）
    cx.update(gpui_kit::init);
    let (mut visual, nav_log) = bridge_probe_window(
        &mut cx,
        r#"#{ type: "vstack", gap: 8, children: [
            #{ type: "tabs", id: "t1", tabs: [ #{ label: "唯一", children: [] } ] },
            #{ type: "text_area", id: "ta1", value: "初值", rows: 4 },
            #{ type: "chip_row", id: "cr1", children: [
                #{ type: "chip", text: "x" },
            ] },
        ] }"#,
        events.clone(),
    );
    // 关键断言：两帧绘制（实体惰性创建 + 跨帧复用）都不 panic
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
    assert!(events.borrow().is_empty());
    // 渲染期发布导航表：三控件都缺席（本期约定，登记了反而给手柄一个
    // confirm 无语义的落点）
    assert!(
        nav_log.borrow().is_empty(),
        "v1.3 控件不应进导航表：{:?}",
        nav_log.borrow()
    );
}

/// input 进导航表（roadmap §4.6）：手柄光标能停在输入框上，confirm 语义 =
/// 仅聚焦/取消聚焦（NavActivate::Input，不产生 UiEvent）。聚焦环与事件
/// 语义由宿主按变体自行落地；这里钉「登记进表 + 变体正确」。
#[test]
fn input_node_registers_for_nav() {
    let manifest = "\
id = \"input-demo\"
name = \"input demo\"
version = \"0.1.0\"
api_version = 1
entry = \"main.rhai\"
permissions = [\"panel\"]
";
    let script = "\
fn plugin_init() {
    register_panel(\"main\", \"render\", \"right\");
}
fn render() {
    #{
        type: \"vstack\", gap: 8, children: [
            #{ type: \"text\", text: \"地址\" },
            #{ type: \"input\", id: \"url\", placeholder: \"https://…\" },
        ],
    }
}
";
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.load_source(manifest, script).expect("加载测试插件");
    let bridge = UiBridge::new(host, Theme::default());

    let mut cx = TestAppContext::single();
    {
        let visual = cx.add_empty_window();
        let view_entity = visual.new_window_entity(|_, _| BridgeProbe { bridge });
        visual.update_window_entity(&view_entity, |view, window, cx| {
            let panels = view.bridge.panels();
            let panel = panels.first().expect("测试插件应有面板").clone();
            view.bridge.render_panel(&panel, "right", window, cx);
            // 发布本帧导航登记表（dock 渲染结尾会做，宿主自渲染走同一 API）
            view.bridge.publish_nav_items();
            let nav = &view.bridge.nav_items;
            // text 不进表、input 进表
            assert_eq!(nav.len(), 1, "input 应进导航表：{nav:?}");
            assert_eq!(nav[0].panel, "main");
            assert_eq!(nav[0].control, "url");
            assert_eq!(nav[0].zone.as_deref(), Some("right"));
            // confirm 语义 = 仅聚焦（不产生 UiEvent，避免手柄误触发改值）
            assert!(
                matches!(nav[0].activate, NavActivate::Input),
                "input 的 confirm 应是聚焦语义：{:?}",
                nav[0].activate
            );
            // data 应为 None（input 不像 button/item 有业务透传字段）
            assert!(nav[0].data.is_none());
        });
    }
}

/// 渲染函数连错只熔断出错的那个面板：面板不再执行脚本，同插件的别的
/// 面板照常，插件保持启用。
#[test]
fn failing_panel_trips_alone() {
    let host = PluginHost::new(
        SandboxPolicy::default(),
        BreakerConfig {
            max_errors: 3,
            window: std::time::Duration::from_secs(60),
        },
    );
    host.load_source(
        "id = \"p\"\nname = \"p\"\npermissions = [\"panel\", \"storage\"]\n",
        r#"
let hits = 0;
fn plugin_init() {
    register_panel("bad", "renderBad", "right");
    register_panel("good", "renderGood", "right");
}
fn renderBad() { hits += 1; throw "bad"; }
fn renderGood() { #{ type: "text", text: "好" } }
fn hits() { hits; }
"#,
    )
    .expect("加载测试插件");
    let bridge = UiBridge::new(host, Theme::default());

    let mut cx = TestAppContext::single();
    {
        let visual = cx.add_empty_window();
        let view_entity = visual.new_window_entity(|_, _| BridgeProbe { bridge });
        visual.update_window_entity(&view_entity, |view, window, cx| {
            fn panel(bridge: &UiBridge, id: &str) -> pluginkit::PanelEntry {
                bridge
                    .panels()
                    .into_iter()
                    .find(|panel| panel.id == id)
                    .unwrap_or_else(|| panic!("面板 {id} 应已登记"))
            }
            // render_panel 不返回错误：出错时原位画错误占位
            for _ in 0..3 {
                view.bridge
                    .render_panel(&panel(&view.bridge, "bad"), "right", window, cx);
            }
            // 每次现取：不让对 bridge 的借用跨过下面的 render_panel
            fn hits(host: &PluginHost) -> serde_json::Value {
                host.call_plugin_fn("p", "hits", &[]).unwrap()
            }
            assert_eq!(hits(&view.bridge.host), 3);
            let tripped = view.bridge.host.tripped_sites("p");
            assert_eq!(tripped.len(), 1, "{tripped:?}");
            assert_eq!(tripped[0].0, "面板 \"bad\"");

            view.bridge
                .render_panel(&panel(&view.bridge, "bad"), "right", window, cx);
            assert_eq!(hits(&view.bridge.host), 3, "熔断后渲染函数不再执行");
            let shown = format!("{:?}", view.bridge.error_for("bad"));
            assert!(shown.contains("已熔断"), "面板上说明它已熔断: {shown}");
            view.bridge
                .render_panel(&panel(&view.bridge, "good"), "right", window, cx);
            assert!(
                view.bridge.error_for("good").is_none(),
                "同插件的另一个面板照常渲染"
            );
            assert!(matches!(
                view.bridge.host.plugin_state("p"),
                Some(pluginkit::PluginState::Active)
            ));
        });
    }
}

/// stack 的 `padding`：数字是四边各留的像素数，`true` 用宿主主题的标准留白。
/// 量的是探针 item 在窗口里的实际位置，对照没有 padding 的同一棵树。
mod stack_padding {
    use super::*;

    /// 带自定义主题的探针：宿主的留白档位要能换掉才算可配置。
    struct ThemedProbe {
        tree: UiNode,
        theme: Theme,
    }

    impl Render for ThemedProbe {
        fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let sink = Sink::new("probe", &cx.entity());
            let items = RefCell::new(Vec::new());
            let mut nav = NavRegistry {
                items: &items,
                focus: &None,
                zone: None,
                focused_bounds: None,
            };
            div()
                .size_full()
                .debug_selector(|| "spacing-root".to_string())
                .child(render_node(&self.tree, &sink, &self.theme, &mut nav, None))
        }
    }

    impl UiEventTarget for ThemedProbe {
        fn on_ui_event(&mut self, _ev: UiEvent, _cx: &mut Context<Self>) {}
    }

    /// 画一棵「容器包一个 id 为 probe 的 item」，返回 item 左上角相对容器的偏移。
    fn offset(kind: &str, padding: Option<Value>, theme: Theme) -> (f32, f32, f32) {
        let attrs: Vec<(&str, Value)> = padding.map(|p| vec![("padding", p)]).unwrap_or_default();
        offset_with(kind, &attrs, theme)
    }

    /// 同上，容器的属性由 `attrs` 给。返回（内容离容器左边的距离，离上边的
    /// 距离，离右边的距离）：右边也要量，撑满宽度的容器加外边距时会往右溢出。
    fn offset_with(kind: &str, attrs: &[(&str, Value)], theme: Theme) -> (f32, f32, f32) {
        let mut cx = TestAppContext::single();
        let mut node = json!({
            "type": kind,
            "gap": 0,
            "children": [
                { "type": "item", "id": "probe", "children": [ { "type": "text", "text": "探针" } ] }
            ]
        });
        for (key, value) in attrs {
            node[*key] = value.clone();
        }
        let handle = cx.add_window(|_, _| ThemedProbe {
            tree: tree_from_json(node),
            theme,
        });
        let mut visual = VisualTestContext::from_window(handle.into(), &cx);
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let probe = visual
            .debug_bounds("ui-item-probe")
            .expect("探针 item 应可定位");
        let root = visual.debug_bounds("spacing-root").expect("根应可定位");
        (
            f32::from(probe.origin.x - root.origin.x),
            f32::from(probe.origin.y - root.origin.y),
            f32::from(root.right() - probe.right()),
        )
    }

    fn assert_offset(actual: (f32, f32, f32), want: f32) {
        let close = |a: f32, b: f32| (a - b).abs() < 0.01;
        assert!(
            close(actual.0, want) && close(actual.1, want) && close(actual.2, want),
            "左、上、右应各留 {want}px，实际（左, 上, 右）= {actual:?}"
        );
    }

    #[test]
    fn padding_offsets_the_stack_content_on_all_four_sides() {
        for kind in ["vstack", "hstack"] {
            // 缺省、false、0：与从前一样没有留白
            for padding in [None, Some(json!(false)), Some(json!(0))] {
                assert_offset(offset(kind, padding, Theme::default()), 0.0);
            }
            assert_offset(offset(kind, Some(json!(20)), Theme::default()), 20.0);
        }
    }

    #[test]
    fn padding_true_follows_the_host_theme() {
        // 宿主把标准留白定成 24：写 true 的容器跟着变
        let roomy = Theme {
            padding: 24.0,
            ..Theme::default()
        };
        assert_offset(offset("vstack", Some(json!(true)), roomy.clone()), 24.0);
        assert_offset(offset("hstack", Some(json!(true)), roomy.clone()), 24.0);
        // 脚本给了数字就以脚本的为准，不看主题
        assert_offset(offset("vstack", Some(json!(6)), roomy), 6.0);
        // 没要留白的容器不受宿主调档影响
        assert_offset(
            offset(
                "vstack",
                None,
                Theme {
                    padding: 24.0,
                    ..Theme::default()
                },
            ),
            0.0,
        );
    }

    #[test]
    fn margin_offsets_the_stack_without_overflowing_and_adds_to_padding() {
        for kind in ["vstack", "hstack"] {
            // 缺省、false、null：与从前一样没有
            for margin in [None, Some(json!(false)), Some(json!(null))] {
                let attrs: Vec<(&str, Value)> =
                    margin.map(|m| vec![("margin", m)]).unwrap_or_default();
                assert_offset(offset_with(kind, &attrs, Theme::default()), 0.0);
            }
            assert_offset(
                offset_with(kind, &[("margin", json!(20))], Theme::default()),
                20.0,
            );
        }
        // 宿主把标准外边距定成 24：写 true 的容器跟着变
        let roomy = Theme {
            margin: 24.0,
            ..Theme::default()
        };
        assert_offset(
            offset_with("vstack", &[("margin", json!(true))], roomy.clone()),
            24.0,
        );
        // 和内边距叠加：内容离容器外沿 = 外边距 + 内边距
        assert_offset(
            offset_with(
                "hstack",
                &[("margin", json!(true)), ("padding", json!(6))],
                roomy,
            ),
            30.0,
        );
        // 没要外边距的容器不受宿主调档影响
        assert_offset(
            offset_with(
                "vstack",
                &[],
                Theme {
                    margin: 24.0,
                    ..Theme::default()
                },
            ),
            0.0,
        );
    }
}

/// 宿主界面里的扩展点：`render_extension_point(kind)` 把插件登记到这个种类
/// 的贡献按登记顺序排进一个滚动区；一条出错只占它自己的位置。
mod extension_point {
    use super::*;

    struct ExtProbe {
        bridge: UiBridge,
        events: EventLog,
        /// 置位后下一帧渲染前让插件撤销 advanced 那条登记。
        remove_advanced: Rc<std::cell::Cell<bool>>,
    }

    impl Render for ExtProbe {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            if self.remove_advanced.replace(false) {
                self.bridge
                    .host
                    .call_plugin_fn("ext-demo", "remove_advanced", &[])
                    .unwrap();
            }
            let settings = self
                .bridge
                .render_extension_point("settings_section", window, cx);
            // 没有插件登记的种类：空元素，不该在宿主布局里占地方
            let nobody = self.bridge.render_extension_point("nobody", window, cx);
            div()
                .size_full()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex_1()
                        .min_h_0()
                        .child(div().size_full().child(settings)),
                )
                .child(
                    div()
                        .debug_selector(|| "empty-slot".to_string())
                        .child(nobody),
                )
        }
    }

    impl UiEventTarget for ExtProbe {
        fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
            self.bridge.dispatch_standard(ev.clone(), cx);
            self.events.borrow_mut().push(ev);
        }
    }

    #[test]
    fn extension_point_stacks_contributions_and_isolates_failures() {
        let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
        host.register_extension_kind("settings_section", "panel");
        host.load_source(
            "id = \"ext-demo\"\nname = \"ext demo\"\npermissions = [\"panel\"]\n",
            r#"
fn plugin_init() {
    register_extension("settings_section", "general", "render_general", #{});
    register_extension("settings_section", "broken", "render_broken", #{});
    register_extension("settings_section", "advanced", "render_advanced", #{});
}
fn render_general() {
    #{ type: "item", id: "general-item", children: [ #{ type: "text", text: "通用" } ] }
}
fn render_broken() { throw "boom"; }
fn render_advanced() {
    #{ type: "item", id: "advanced-item", children: [ #{ type: "text", text: "高级" } ] }
}
fn remove_advanced() { unregister_extension("settings_section", "advanced"); }
"#,
        )
        .expect("加载测试插件");
        let events: EventLog = Rc::new(RefCell::new(Vec::new()));
        let remove_advanced = Rc::new(std::cell::Cell::new(false));
        let bridge = UiBridge::new(host, Theme::default());

        let mut cx = TestAppContext::single();
        let handle = cx.add_window(|_, _| ExtProbe {
            bridge,
            events: events.clone(),
            remove_advanced: remove_advanced.clone(),
        });
        let mut visual = VisualTestContext::from_window(handle.into(), &cx);
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });

        // 按登记顺序从上到下；出错的那条不留控件，也不拖累前后的
        let general = visual
            .debug_bounds("ui-item-general-item")
            .expect("第一条贡献应在帧上");
        let advanced = visual
            .debug_bounds("ui-item-advanced-item")
            .expect("出错那条之后的贡献照常渲染");
        assert!(
            general.origin.y < advanced.origin.y,
            "{general:?} {advanced:?}"
        );
        // 没有登记的扩展点高度为 0
        let empty = visual.debug_bounds("empty-slot").expect("空槽应可定位");
        assert_eq!(f32::from(empty.size.height), 0.0, "{empty:?}");

        // 贡献里的控件事件照常回投，panel 指明是哪个扩展点的哪一条
        visual.simulate_click(general.center(), Modifiers::none());
        let got = events.borrow();
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(got[0].panel, "settings_section/ext-demo/general");
        assert_eq!(got[0].control, "general-item");
        drop(got);

        // 插件撤销登记后，下一帧就没有这一条
        remove_advanced.set(true);
        visual.update(|window, cx| {
            let _ = window.draw(cx);
        });
        assert!(
            visual.debug_bounds("ui-item-advanced-item").is_none(),
            "撤销的登记不应再渲染"
        );
        assert!(visual.debug_bounds("ui-item-general-item").is_some());
    }
}
