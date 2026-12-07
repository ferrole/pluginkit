//! 插件面板放进 portal 的集成测试（gpui 无头测试窗口 + 真实鼠标事件注入）。
//!
//! 钉住的是借宿主视图渲染这条路的各个环节：面板落在 `register_panel` 的
//! zone 上、控件事件照常回到宿主和插件、宿主重绘时面板跟着重绘、单独渲染
//! 的界面的导航表跟着显示状态走、撤掉的插件离开排布、排布存取之后还在。

use std::cell::RefCell;
use std::rc::Rc;

use anycms_gpui::{TabStyle, TabVariant};
use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement, Render, Styled,
    TestAppContext, VisualContext, VisualTestContext, Window, div,
};
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};
use pluginkit_gpui::portal::{DockPlacement, HostPanel, PluginPanels, Portal, PortalLayout};
use pluginkit_gpui::render::UiEventTarget;
use pluginkit_gpui::{DockAction, DockZone};
use pluginkit_gpui::{HostView, Theme, UiBridge, UiEvent};
use serde_json::{Value, json};

const PANEL_NAME: &str = "test-plugin-panel";

type EventLog = Rc<RefCell<Vec<UiEvent>>>;

fn center(
    bridge: &mut UiBridge,
    window: &mut Window,
    cx: &mut Context<Host>,
) -> gpui_kit::AnyElement {
    bridge.render_extension_point("home_card", window, cx)
}

struct Host {
    bridge: UiBridge,
    portal: Option<Portal>,
    panels: Option<PluginPanels<Host>>,
    events: EventLog,
}

impl UiEventTarget for Host {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        self.events.borrow_mut().push(ev.clone());
        self.bridge.dispatch_standard(ev, cx);
    }
}

impl HostView for Host {
    fn bridge(&self) -> &UiBridge {
        &self.bridge
    }
    fn bridge_mut(&mut self) -> &mut UiBridge {
        &mut self.bridge
    }
}

impl Render for Host {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let panels = self
            .panels
            .get_or_insert_with(|| PluginPanels::new(PANEL_NAME, &this));
        let portal = self.portal.get_or_insert_with(|| {
            let portal = pluginkit_gpui::portal::open("test", &self.bridge.theme(), window, cx);
            let page = cx.new(|cx| HostPanel::new("center", "主内容", &this, center, cx));
            portal.set_center(PortalLayout::single(page), window, cx);
            HostPanel::register("center", "主内容", &this, center, &portal, cx);
            panels.register(&portal, cx);
            portal
        });
        panels.sync(&self.bridge, portal, window, cx);
        panels.sync_dock_nav(portal, &mut self.bridge, cx);
        div().size_full().child(portal.view())
    }
}

/// 加载一块面板的插件：`render` 画一个带 data 的条目，每画一次 `hits` 加一。
fn load_panel_plugin(host: &PluginHost, id: &str, zone: &str, control: &str) {
    host.load_source(
        &format!(
            "id = \"{id}\"\nname = \"{id}\"\npermissions = [\"panel\", \"hooks\", \"storage\"]\n"
        ),
        &format!(
            r#"
let hits = 0;
fn plugin_init() {{
    register_panel("{id}", "render", "{zone}");
    register_hook("ui_event", "on_ui_event");
}}
fn render() {{
    hits += 1;
    #{{ type: "vstack", gap: 8, padding: true, children: [
        #{{ type: "text", text: "面板 {id}" }},
        #{{ type: "item", id: "{control}", data: #{{ n: 7 }},
            children: [ #{{ type: "text", text: "按我" }} ] }},
    ] }}
}}
fn on_ui_event(ev) {{ storage_set("seen", `${{ev.panel}}:${{ev.control}}:${{ev.data.n}}`); }}
fn seen() {{ storage_get_or("seen", "none"); }}
fn hits() {{ hits; }}
"#
        ),
    )
    .expect("加载测试插件");
}

/// 开一个宿主窗口：左右各一块插件面板，中间是宿主自己的内容，带一个
/// 插件注入的扩展点。
fn open(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Host>, EventLog) {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("home_card", "panel");
    load_panel_plugin(&host, "west", "left", "go");
    load_panel_plugin(&host, "east", "right", "hi");
    host.load_source(
        "id = \"cards\"\nname = \"卡片\"\npermissions = [\"panel\", \"hooks\", \"storage\"]\n",
        r#"
fn plugin_init() {
    register_extension("home_card", "status", "render_status", #{});
    register_hook("ui_event", "on_ui_event");
}
fn render_status() {
    #{ type: "item", id: "hello", children: [ #{ type: "text", text: "注入的卡片" } ] }
}
fn on_ui_event(ev) { storage_set("seen", `${ev.panel}:${ev.control}`); }
fn seen() { storage_get_or("seen", "none"); }
"#,
    )
    .expect("加载测试插件");

    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let bridge = UiBridge::new(host, Theme::default());
    let log = events.clone();
    let window = cx.add_window(move |_, _| Host {
        bridge,
        portal: None,
        panels: None,
        events: log,
    });
    let root = cx.update(|cx| window.root(cx)).unwrap();
    (
        VisualTestContext::from_window(window.into(), cx),
        root,
        events,
    )
}

fn draw(visual: &mut VisualTestContext) {
    visual.update(|window, cx| {
        let _ = window.draw(cx);
    });
}

/// 画到稳：宿主重绘后通知到面板是这帧之后的事，面板要下一帧才重画。
fn settle(visual: &mut VisualTestContext) {
    draw(visual);
    visual.run_until_parked();
    draw(visual);
    visual.run_until_parked();
}

fn call<T: HostView>(root: &Entity<T>, cx: &mut TestAppContext, plugin: &str, f: &str) -> Value {
    cx.update_entity(root, |host, _| {
        host.bridge().host.call_plugin_fn(plugin, f, &[]).unwrap()
    })
}

/// (面板, 控件, 分区)：宿主手柄导航看到的表。
fn nav<T: HostView>(
    root: &Entity<T>,
    cx: &mut TestAppContext,
) -> Vec<(String, String, Option<String>)> {
    cx.update_entity(root, |host, _| {
        host.bridge()
            .nav_items
            .iter()
            .map(|item| (item.panel.clone(), item.control.clone(), item.zone.clone()))
            .collect::<Vec<_>>()
    })
}

#[test]
fn panels_dock_by_zone_and_send_events_to_the_host() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, events) = open(&mut cx);
    settle(&mut visual);

    visual.update_window_entity(&root, |host, _, cx| {
        let portal = host.portal.as_ref().expect("第一帧就该建好 portal");
        assert_eq!(portal.panels(DockPlacement::Left, cx).len(), 1);
        assert_eq!(portal.panels(DockPlacement::Right, cx).len(), 1);
        assert_eq!(
            portal.panels(DockPlacement::Center, cx).len(),
            1,
            "中间只有宿主自己的内容"
        );
    });
    // 宿主的内容排最前；停靠区自己的部件（收起、页签）排在同一区的面板前面
    assert_eq!(
        nav(&root, &mut cx),
        [
            ("home_card/cards/status".into(), "hello".into(), None),
            (
                "dock".into(),
                "collapse-zone-left".into(),
                Some("left".into())
            ),
            ("west".into(), "go".into(), Some("left".into())),
            (
                "dock".into(),
                "collapse-zone-right".into(),
                Some("right".into())
            ),
            ("east".into(), "hi".into(), Some("right".into())),
        ]
    );
    assert_eq!(call(&root, &mut cx, "west", "seen"), json!("none"));

    // 面板里的条目：事件到宿主，也到归属的插件
    let at = visual
        .debug_bounds("ui-item-go")
        .expect("左区面板的条目应可定位");
    visual.simulate_click(at.center(), Modifiers::none());
    visual.run_until_parked();
    assert_eq!(call(&root, &mut cx, "west", "seen"), json!("west:go:7"));
    assert_eq!(
        call(&root, &mut cx, "east", "seen"),
        json!("none"),
        "别的插件收不到"
    );
    {
        let events = events.borrow();
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(events[0].panel, "west");
        assert_eq!(events[0].control, "go");
    }

    // 宿主自己的内容里，插件注入的那一块：同一个办法
    let at = visual
        .debug_bounds("ui-item-hello")
        .expect("扩展点的条目应可定位");
    visual.simulate_click(at.center(), Modifiers::none());
    visual.run_until_parked();
    assert_eq!(
        call(&root, &mut cx, "cards", "seen"),
        json!("home_card/cards/status:hello")
    );
}

/// 事件泵派发完会重绘宿主；面板是自己重绘的界面，不跟着宿主走的话，
/// 点完按钮树不会更新。
#[test]
fn panel_rerenders_after_its_own_event() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, _) = open(&mut cx);
    settle(&mut visual);
    let first = call(&root, &mut cx, "east", "hits").as_i64().unwrap();

    let at = visual
        .debug_bounds("ui-item-hi")
        .expect("右区面板的条目应可定位");
    visual.simulate_click(at.center(), Modifiers::none());
    draw(&mut visual);
    visual.run_until_parked();
    draw(&mut visual);
    assert!(
        call(&root, &mut cx, "east", "hits").as_i64().unwrap() > first,
        "面板自己发出的事件处理完，面板要重画"
    );
}

/// 同一个页签组里只有当前页在屏幕上：它的条目在导航表里，别的页的不在。
#[test]
fn only_the_displayed_tab_is_in_the_nav_table() {
    let mut cx = TestAppContext::single();
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("home_card", "panel");
    load_panel_plugin(&host, "one", "left", "go");
    load_panel_plugin(&host, "two", "left", "go");
    let bridge = UiBridge::new(host, Theme::default());
    let window = cx.add_window(|_, _| Host {
        bridge,
        portal: None,
        panels: None,
        events: Rc::new(RefCell::new(Vec::new())),
    });
    let root = cx.update(|cx| window.root(cx)).unwrap();
    let mut visual = VisualTestContext::from_window(window.into(), &cx);
    settle(&mut visual);

    // 后放进来的那一页显示着；页签组里另一页有一项「切过去」
    let dock = |control: &str| ("dock".to_owned(), control.to_owned(), Some("left".into()));
    assert_eq!(
        nav(&root, &mut cx),
        [
            dock("collapse-zone-left"),
            dock("tab-left-one"),
            ("two".into(), "go".into(), Some("left".into()))
        ]
    );
    assert!(visual.debug_bounds("ui-item-go").is_some());

    let first = cx.update_entity(&root, |host, _| {
        host.panels.as_ref().unwrap().get("one", "one").unwrap()
    });
    visual.update_window_entity(&root, |host, window, cx| {
        host.portal
            .as_ref()
            .unwrap()
            .select_panel(&first, window, cx);
    });
    // 显示与否是下一拍才告诉面板的
    visual.run_until_parked();
    draw(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        [
            dock("collapse-zone-left"),
            dock("tab-left-two"),
            ("one".into(), "go".into(), Some("left".into()))
        ]
    );
}

/// 插件停用、卸载之后，它的面板离开排布，导航条目一并摘掉。
#[test]
fn panels_of_a_removed_plugin_leave_the_portal() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, _) = open(&mut cx);
    settle(&mut visual);

    visual.update_window_entity(&root, |host, _, cx| {
        let _ = host.bridge.host.disable("west", "测试停用");
        host.bridge.forget_plugin("west");
        cx.notify();
    });
    settle(&mut visual);

    visual.update_window_entity(&root, |host, _, cx| {
        let portal = host.portal.as_ref().expect("portal");
        assert!(portal.panels(DockPlacement::Left, cx).is_empty());
        assert_eq!(portal.panels(DockPlacement::Right, cx).len(), 1);
    });
    assert!(
        visual.debug_bounds("ui-item-go").is_none(),
        "停用的插件不该再画出来"
    );
    assert_eq!(
        nav(&root, &mut cx),
        [
            ("home_card/cards/status".into(), "hello".into(), None),
            (
                "dock".into(),
                "collapse-zone-right".into(),
                Some("right".into())
            ),
            ("east".into(), "hi".into(), Some("right".into())),
        ]
    );
}

/// 排布存了再取回来，面板还是原来那些视图；存盘之后才没了的插件，
/// 载入时留下的页签由对账拿掉。
#[test]
fn layout_round_trips_and_drops_panels_whose_plugin_is_gone() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, _) = open(&mut cx);
    settle(&mut visual);

    let saved = visual.update_window_entity(&root, |host, _, cx| {
        host.portal.as_ref().expect("portal").dump(cx)
    });
    let before = nav(&root, &mut cx);
    let first = call(&root, &mut cx, "east", "hits").as_i64().unwrap();

    visual.update_window_entity(&root, |host, window, cx| {
        host.portal
            .as_ref()
            .expect("portal")
            .load(saved, window, cx)
            .expect("载入排布");
    });
    settle(&mut visual);
    assert_eq!(nav(&root, &mut cx), before, "载入之后还是那三块界面");
    let at = visual
        .debug_bounds("ui-item-hi")
        .expect("右区面板的条目应可定位");
    visual.simulate_click(at.center(), Modifiers::none());
    visual.run_until_parked();
    assert_eq!(call(&root, &mut cx, "east", "seen"), json!("east:hi:7"));
    assert!(
        call(&root, &mut cx, "east", "hits").as_i64().unwrap() > first,
        "载入之后面板还在重绘"
    );

    // east 没了以后再载入同一份排布
    let saved = visual.update_window_entity(&root, |host, _, cx| {
        let _ = host.bridge.host.disable("east", "测试停用");
        host.bridge.forget_plugin("east");
        host.portal.as_ref().expect("portal").dump(cx)
    });
    settle(&mut visual);
    visual.update_window_entity(&root, |host, window, cx| {
        host.portal
            .as_ref()
            .expect("portal")
            .load(saved, window, cx)
            .expect("载入排布");
    });
    settle(&mut visual);
    visual.update_window_entity(&root, |host, _, cx| {
        let portal = host.portal.as_ref().expect("portal");
        assert!(
            portal.panels(DockPlacement::Right, cx).is_empty(),
            "没了的插件不留空页签"
        );
        assert_eq!(portal.panels(DockPlacement::Left, cx).len(), 1);
    });
    assert!(visual.debug_bounds("ui-item-hi").is_none());
    assert_eq!(
        nav(&root, &mut cx),
        [
            ("home_card/cards/status".into(), "hello".into(), None),
            (
                "dock".into(),
                "collapse-zone-left".into(),
                Some("left".into())
            ),
            ("west".into(), "go".into(), Some("left".into())),
        ]
    );
}

/// `portal::open` 定下的外观：页签行是下划线样式，页签行上没有放大按钮
/// 和浮出按钮。
#[test]
fn open_uses_underline_tabs_without_zoom_or_floating() {
    let mut cx = TestAppContext::single();
    let (_visual, root, _log) = open(&mut cx);
    let options = cx.update(|cx| {
        let options = root.read(cx).portal.as_ref().expect("portal").options();
        let palette = pluginkit_gpui::portal_palette(&Theme::default());
        (
            options.tab_style.bar(palette),
            options.zoom_buttons,
            options.floating,
        )
    });
    assert_eq!(
        options.0,
        TabVariant::Underline.bar(pluginkit_gpui::portal_palette(&Theme::default()))
    );
    assert_ne!(
        options.0,
        TabVariant::Raised.bar(pluginkit_gpui::portal_palette(&Theme::default()))
    );
    assert!(!options.1, "页签行上不该有放大按钮");
    assert!(!options.2, "页签行上不该有浮出按钮");
}

/// 停靠区自己的部件在手柄导航表里：收起一条停靠区，它的页签和面板都
/// 让位给「重开」；页签组里的其他页各有一项，确认就切过去。整页盖上来
/// 时界面的条目能整个收起来。
#[test]
fn dock_chrome_actions_work() {
    let mut cx = TestAppContext::single();
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("home_card", "panel");
    load_panel_plugin(&host, "one", "left", "go");
    load_panel_plugin(&host, "two", "left", "go");
    let bridge = UiBridge::new(host, Theme::default());
    let window = cx.add_window(|_, _| Host {
        bridge,
        portal: None,
        panels: None,
        events: Rc::new(RefCell::new(Vec::new())),
    });
    let root = cx.update(|cx| window.root(cx)).unwrap();
    let mut visual = VisualTestContext::from_window(window.into(), &cx);
    settle(&mut visual);

    let dock = |control: &str| ("dock".to_owned(), control.to_owned(), Some("left".into()));
    let shown = [
        dock("collapse-zone-left"),
        dock("tab-left-one"),
        ("two".into(), "go".into(), Some("left".into())),
    ];
    assert_eq!(nav(&root, &mut cx), shown);
    let apply = |visual: &mut VisualTestContext, action: DockAction| {
        visual.update_window_entity(&root, |host, window, cx| {
            let portal = host.portal.clone().expect("portal");
            host.panels
                .as_ref()
                .expect("对账")
                .apply(&portal, &action, window, cx);
            cx.notify();
        });
    };
    let key_of = |cx: &mut TestAppContext, plugin: &str| {
        cx.update_entity(&root, |host, cx| {
            host.panels
                .as_ref()
                .unwrap()
                .get(plugin, plugin)
                .unwrap()
                .read(cx)
                .key()
        })
    };

    apply(&mut visual, DockAction::ToggleZone(DockZone::Left));
    settle(&mut visual);
    assert_eq!(nav(&root, &mut cx), [dock("expand-left")], "收起后只剩重开");
    assert!(visual.debug_bounds("ui-item-go").is_none());

    apply(&mut visual, DockAction::ToggleZone(DockZone::Left));
    settle(&mut visual);
    assert_eq!(nav(&root, &mut cx), shown);

    // 切到 one：显示与否下一拍才告诉面板
    apply(
        &mut visual,
        DockAction::Tab(DockZone::Left, key_of(&mut cx, "one")),
    );
    settle(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        [
            dock("collapse-zone-left"),
            dock("tab-left-two"),
            ("one".into(), "go".into(), Some("left".into()))
        ]
    );
    // 当前页再切一次：没有变化
    apply(
        &mut visual,
        DockAction::Tab(DockZone::Left, key_of(&mut cx, "one")),
    );
    settle(&mut visual);
    assert_eq!(
        nav(&root, &mut cx)[2],
        ("one".into(), "go".into(), Some("left".into()))
    );

    // 整页盖上来：界面的条目收起来，整页自己的条目留着
    visual.update_window_entity(&root, |host, _, cx| {
        host.bridge.hide_surfaces();
        host.bridge.publish_nav_items();
        cx.notify();
    });
    draw(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        Vec::<(String, String, Option<String>)>::new()
    );
    visual.update_window_entity(&root, |host, _, cx| {
        host.bridge.show_surfaces();
        cx.notify();
    });
    draw(&mut visual);
    assert_eq!(nav(&root, &mut cx).len(), 3);
}

/// 把整个宿主视图借给中间那一页（`HostPanel::borrow`）：`draw` 里用得到宿主
/// 自己的字段，也能照常调桥渲染扩展点；排布存了再取回来，这一页认得回来。
#[test]
fn host_page_can_borrow_the_whole_host_view() {
    use std::cell::Cell;

    struct Owner {
        bridge: UiBridge,
        portal: Option<Portal>,
        /// 中间那一页画了几次：证明 `draw` 真的拿到了宿主自己的字段
        taps: Rc<Cell<usize>>,
    }

    impl Render for Owner {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let this = cx.entity();
            let portal = self.portal.get_or_insert_with(|| {
                let portal =
                    pluginkit_gpui::portal::open("owner", &self.bridge.theme(), window, cx);
                let draw = |this: &mut Owner, window: &mut Window, cx: &mut Context<Owner>| {
                    this.taps.set(this.taps.get() + 1);
                    let cards = this.bridge.render_extension_point("home_card", window, cx);
                    // 这一页是宿主自己画的：登记进本帧的条目要自己发布
                    this.bridge.publish_nav_items();
                    div().size_full().child(cards).into_any_element()
                };
                let page =
                    cx.new(|cx| HostPanel::borrow("owner-center", "主内容", &this, draw, cx));
                portal.set_center(PortalLayout::single(page), window, cx);
                HostPanel::register_borrow("owner-center", "主内容", &this, draw, &portal, cx);
                portal
            });
            div().size_full().child(portal.view())
        }
    }

    impl UiEventTarget for Owner {
        fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
            self.bridge.dispatch_standard(ev, cx);
        }
    }

    impl HostView for Owner {
        fn bridge(&self) -> &UiBridge {
            &self.bridge
        }
        fn bridge_mut(&mut self) -> &mut UiBridge {
            &mut self.bridge
        }
    }

    let mut cx = TestAppContext::single();
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("home_card", "panel");
    host.load_source(
        "id = \"cards\"\nname = \"卡片\"\npermissions = [\"panel\", \"hooks\", \"storage\"]\n",
        r#"
fn plugin_init() {
    register_extension("home_card", "status", "render_status", #{});
    register_hook("ui_event", "on_ui_event");
}
fn render_status() {
    #{ type: "item", id: "hello", children: [ #{ type: "text", text: "注入的卡片" } ] }
}
fn on_ui_event(ev) { storage_set("seen", `${ev.panel}:${ev.control}`); }
fn seen() { storage_get_or("seen", "none"); }
"#,
    )
    .expect("加载测试插件");
    let bridge = UiBridge::new(host, Theme::default());
    let taps = Rc::new(Cell::new(0));
    let log = taps.clone();
    let window = cx.add_window(|_, _| Owner {
        bridge,
        portal: None,
        taps: log,
    });
    let root = cx.update(|cx| window.root(cx)).unwrap();
    let mut visual = VisualTestContext::from_window(window.into(), &cx);
    settle(&mut visual);

    assert_eq!(taps.get(), 1, "宿主没有重绘过的这一阵，这一页只画了一次");
    assert_eq!(
        nav(&root, &mut cx),
        [("home_card/cards/status".into(), "hello".into(), None)]
    );
    let at = visual
        .debug_bounds("ui-item-hello")
        .expect("扩展点的条目应可定位");
    visual.simulate_click(at.center(), Modifiers::none());
    visual.run_until_parked();
    assert_eq!(
        call(&root, &mut cx, "cards", "seen"),
        json!("home_card/cards/status:hello")
    );
    assert!(taps.get() > 1, "宿主处理完事件重绘，这一页跟着重绘");

    let saved = visual.update_window_entity(&root, |owner, _, cx| {
        owner.portal.as_ref().unwrap().dump(cx)
    });
    let before = taps.get();
    visual.update_window_entity(&root, |owner, window, cx| {
        owner
            .portal
            .as_ref()
            .unwrap()
            .load(saved, window, cx)
            .expect("载入排布");
    });
    settle(&mut visual);
    assert!(
        taps.get() > before,
        "载入之后中间那一页照原样重建，还在重绘"
    );
    assert_eq!(
        nav(&root, &mut cx),
        [("home_card/cards/status".into(), "hello".into(), None)]
    );
}
