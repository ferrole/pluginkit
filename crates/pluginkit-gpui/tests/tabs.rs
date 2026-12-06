//! 扩展点的页签组（`ExtensionTabs`）的集成测试：每条贡献一页，只有当前页
//! 画在屏幕上、在导航表里；页里的控件事件回到宿主和归属的插件；插件停用
//! 之后它的页签消失，别的页不会被选错。

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::{
    AppContext as _, Context, Entity, IntoElement, Modifiers, ParentElement, Render, Styled,
    TestAppContext, VisualTestContext, Window, div,
};
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};
use pluginkit_gpui::render::UiEventTarget;
use pluginkit_gpui::{ExtensionTabs, HostView, Theme, UiBridge, UiEvent};
use serde_json::{Value, json};

type EventLog = Rc<RefCell<Vec<UiEvent>>>;

struct Host {
    bridge: UiBridge,
    tabs: Option<Entity<ExtensionTabs<Host>>>,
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let tabs = self.tabs.get_or_insert_with(|| {
            let palette = pluginkit_gpui::portal_palette(&self.bridge.theme());
            cx.new(|cx| ExtensionTabs::new("settings_section", palette, &this, cx))
        });
        div().size_full().flex().flex_col().child(tabs.clone())
    }
}

/// 开一个宿主窗口，扩展点 `settings_section` 里有三条贡献：「general」
/// 「about」（`opts.label` 起的名「关于」）和一条匿名的。
fn open(cx: &mut TestAppContext) -> (VisualTestContext, Entity<Host>, EventLog) {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("settings_section", "panel");
    for (id, key, opts, control) in [
        ("one", "\"general\"", "#{}", "general"),
        ("two", "\"about\"", "#{ label: \"关于\" }", "about"),
        ("three", "\"\"", "#{}", "three"),
    ] {
        host.load_source(
            &format!(
                "id = \"{id}\"\nname = \"{id}\"\npermissions = [\"panel\", \"hooks\", \"storage\"]\n"
            ),
            &format!(
                r#"
fn plugin_init() {{
    register_extension("settings_section", {key}, "render", {opts});
    register_hook("ui_event", "on_ui_event");
}}
fn render() {{
    #{{ type: "item", id: "{control}", children: [ #{{ type: "text", text: "{id}" }} ] }}
}}
fn on_ui_event(ev) {{ storage_set("seen", `${{ev.panel}}:${{ev.control}}`); }}
fn seen() {{ storage_get_or("seen", "none"); }}
"#
            ),
        )
        .expect("加载测试插件");
    }

    let events: EventLog = Rc::new(RefCell::new(Vec::new()));
    let bridge = UiBridge::new(host, Theme::default());
    let log = events.clone();
    let window = cx.add_window(|_, _| Host {
        bridge,
        tabs: None,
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

fn settle(visual: &mut VisualTestContext) {
    draw(visual);
    visual.run_until_parked();
    draw(visual);
    visual.run_until_parked();
}

fn call(root: &Entity<Host>, cx: &mut TestAppContext, plugin: &str, f: &str) -> Value {
    cx.update_entity(root, |host, _| {
        host.bridge.host.call_plugin_fn(plugin, f, &[]).unwrap()
    })
}

/// (面板, 控件)：宿主手柄导航看到的表。
fn nav(root: &Entity<Host>, cx: &mut TestAppContext) -> Vec<(String, String)> {
    cx.update_entity(root, |host, _| {
        host.bridge
            .nav_items
            .iter()
            .map(|item| (item.panel.clone(), item.control.clone()))
            .collect::<Vec<_>>()
    })
}

fn select(root: &Entity<Host>, cx: &mut TestAppContext, ix: usize) {
    cx.update_entity(root, |host, cx| {
        host.tabs
            .as_ref()
            .unwrap()
            .update(cx, |tabs, cx| tabs.select(ix, cx));
    });
}

#[test]
fn each_contribution_is_a_page_and_only_the_selected_one_is_live() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, events) = open(&mut cx);
    settle(&mut visual);

    // 头一条贡献是当前页：只有它在屏幕上、在导航表里
    assert_eq!(
        nav(&root, &mut cx),
        [("settings_section/one/general".into(), "general".into())]
    );
    assert!(visual.debug_bounds("ui-item-general").is_some());
    assert!(visual.debug_bounds("ui-item-about").is_none());

    // 选到第二条：页换了，导航表跟着换
    select(&root, &mut cx, 1);
    visual.run_until_parked();
    draw(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        [("settings_section/two/about".into(), "about".into())]
    );
    assert!(visual.debug_bounds("ui-item-general").is_none());
    let at = visual
        .debug_bounds("ui-item-about")
        .expect("当前页的条目应可定位");
    visual.simulate_click(at.center(), Modifiers::none());
    visual.run_until_parked();
    assert_eq!(
        call(&root, &mut cx, "two", "seen"),
        json!("settings_section/two/about:about")
    );
    assert_eq!(call(&root, &mut cx, "one", "seen"), json!("none"));
    assert_eq!(events.borrow().len(), 1, "{:?}", events.borrow());

    // 匿名的第三条
    select(&root, &mut cx, 2);
    visual.run_until_parked();
    draw(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        [("settings_section/three/#2".into(), "three".into())]
    );
    let at = visual
        .debug_bounds("ui-item-three")
        .expect("当前页的条目应可定位");
    visual.simulate_click(at.center(), Modifiers::none());
    visual.run_until_parked();
    assert_eq!(
        call(&root, &mut cx, "three", "seen"),
        json!("settings_section/three/#2:three")
    );

    // 再选一次当前页：没有变化
    select(&root, &mut cx, 2);
    visual.run_until_parked();
    draw(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        [("settings_section/three/#2".into(), "three".into())]
    );
}

/// 选中的页按贡献记：它前面的插件停用之后，选中的还是原来那条贡献。
#[test]
fn selection_follows_the_contribution_not_its_position() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, _) = open(&mut cx);
    settle(&mut visual);
    select(&root, &mut cx, 1);
    visual.run_until_parked();
    draw(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        [("settings_section/two/about".into(), "about".into())]
    );

    cx.update_entity(&root, |host, cx| {
        let _ = host.bridge.host.disable("one", "测试停用");
        host.bridge.forget_plugin("one");
        cx.notify();
    });
    settle(&mut visual);
    // 「关于」现在是第一页，还是选中着
    assert_eq!(
        nav(&root, &mut cx),
        [("settings_section/two/about".into(), "about".into())]
    );
    assert!(visual.debug_bounds("ui-item-about").is_some());
    assert!(visual.debug_bounds("ui-item-general").is_none());
}

/// 当前页的插件停用了：它的条目从导航表里摘掉，选中落到剩下的第一页。
#[test]
fn removing_the_selected_contribution_falls_back_to_the_first_page() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, _) = open(&mut cx);
    settle(&mut visual);
    select(&root, &mut cx, 1);
    visual.run_until_parked();
    draw(&mut visual);

    cx.update_entity(&root, |host, cx| {
        let _ = host.bridge.host.disable("two", "测试停用");
        host.bridge.forget_plugin("two");
        cx.notify();
    });
    settle(&mut visual);
    assert_eq!(
        nav(&root, &mut cx),
        [("settings_section/one/general".into(), "general".into())]
    );
    assert!(
        visual.debug_bounds("ui-item-about").is_none(),
        "停用的插件不该再画出来"
    );
    assert!(visual.debug_bounds("ui-item-general").is_some());
}

/// 最后一条贡献没了：页签组是空的，导航表里不留条目。
#[test]
fn no_contributions_leaves_nothing_behind() {
    let mut cx = TestAppContext::single();
    let (mut visual, root, _) = open(&mut cx);
    settle(&mut visual);
    cx.update_entity(&root, |host, cx| {
        for id in ["one", "two", "three"] {
            let _ = host.bridge.host.disable(id, "测试停用");
            host.bridge.forget_plugin(id);
        }
        cx.notify();
    });
    settle(&mut visual);
    assert_eq!(nav(&root, &mut cx), Vec::<(String, String)>::new());
    assert!(visual.debug_bounds("ui-item-general").is_none());
    assert!(visual.debug_bounds("ui-item-about").is_none());
    assert!(visual.debug_bounds("ui-item-three").is_none());
}
