//! 出图给人看的快照：用 GPUI 的离屏渲染器在无头窗口里画出来，存成 PNG，
//! 不开可见窗口。
//!
//! 默认跳过，手动跑：
//!
//! ```sh
//! cargo test -p pluginkit-gpui --test snapshots -- --ignored
//! ```
//!
//! 图片写到 `$PLUGINKIT_SNAPSHOT_DIR`，没设时是系统临时目录下的
//! `pluginkit-gpui-snapshots`。这里不做像素比对：布局数值由 `ui_controls.rs`
//! 里的测试钉住，快照只用来看效果。
//!
//! 不用测试框架（Cargo.toml 里 `harness = false`）：真实的平台必须在主线程
//! 上创建，而框架把每个测试放在各自的线程里。同 gpui-kit 自己的渲染测试。

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::{
    AppContext, Context, Entity, HeadlessAppContext, IntoElement, ParentElement, Pixels, Render,
    Size, Styled, Window, div, px, rgb, size,
};
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};
use pluginkit_gpui::render::{NavRegistry, Sink, render_node};
use pluginkit_gpui::{Theme, UiBridge, UiEvent, UiEventTarget};
use serde_json::{Value, json};

fn snapshot_dir() -> PathBuf {
    std::env::var_os("PLUGINKIT_SNAPSHOT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("pluginkit-gpui-snapshots"))
}

/// 真实的文本排版 + Metal 离屏渲染，同 gpui-kit 自己的渲染测试。
fn context() -> HeadlessAppContext {
    let mut cx = HeadlessAppContext::with_platform(
        gpui_kit::platform::current_platform(true).text_system(),
        Arc::new(gpui_kit::assets::Assets),
        gpui_kit::platform::current_headless_renderer,
    );
    cx.update(gpui_kit::init);
    cx
}

/// 在 `size` 大小的无头窗口里画一帧，存成 `file`。
fn snapshot<V: Render>(cx: &mut HeadlessAppContext, size: Size<Pixels>, root: V, file: &str) {
    let handle = cx
        .open_window(size, |_, cx| cx.new(|_| root))
        .expect("打开无头窗口");
    cx.update_window(handle.into(), |_, window, cx| {
        let _ = window.draw(cx);
    })
    .expect("绘制一帧");
    let image = cx
        .capture_screenshot(handle.into())
        .expect("离屏渲染不可用");
    let path = snapshot_dir().join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image.save(&path).expect("写 PNG");
    println!("快照: {}", path.display());
}

/// 快照用的主题：标准留白故意取不同的值，看得出 `true` 跟的是主题。
fn snapshot_theme() -> Theme {
    Theme {
        padding: 12.0,
        margin: 20.0,
        ..Theme::default()
    }
}

/// 宿主容器的底色：容器是透明的，这块颜色透出来的就是插件容器四周的留白。
const HOST_AREA: u32 = 0x6B4A1E;

/// 一张卡片，当容器里的内容。
fn card(text: &str) -> Value {
    json!({ "type": "card", "children": [
        { "type": "text", "text": text },
        { "type": "button", "id": format!("btn-{text}"), "label": "按钮" },
    ] })
}

fn vstack(attrs: Value, children: Value) -> Value {
    let mut node = json!({ "type": "vstack", "gap": 8, "children": children });
    for (key, value) in attrs.as_object().expect("属性是 object map") {
        node[key] = value.clone();
    }
    node
}

struct Sample {
    label: String,
    tree: Value,
}

struct SpacingView {
    theme: Theme,
    samples: Vec<Sample>,
}

impl Render for SpacingView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut col = div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(14.0))
            .p(px(20.0))
            .bg(rgb(0x141414))
            .text_color(rgb(self.theme.text))
            .child("vstack 的 padding / margin")
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.0))
                    .text_size(px(12.0))
                    .child(
                        div()
                            .px(px(8.0))
                            .py(px(2.0))
                            .bg(rgb(HOST_AREA))
                            .child("这块颜色 = 留白（容器自己透明）"),
                    )
                    .child("卡片 = 容器里放的内容")
                    .child(format!(
                        "宿主主题：padding = {}，margin = {}",
                        self.theme.padding, self.theme.margin
                    )),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(self.theme.text_muted))
                    .child(
                        "单看一个容器，内边距和外边距看起来一样；区别在最后两行：挨着别的容器时。",
                    ),
            );
        for sample in &self.samples {
            let sink = Sink::new("snapshot", &cx.entity());
            let items = RefCell::new(Vec::new());
            let mut nav = NavRegistry {
                items: &items,
                focus: &None,
                zone: None,
                focused_bounds: None,
            };
            let tree = pluginkit_gpui::parse_tree(&sample.tree).expect("样例树应合法");
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(16.0))
                    .items_start()
                    .child(div().w(px(270.0)).child(sample.label.clone()))
                    .child(div().flex_1().bg(rgb(HOST_AREA)).child(render_node(
                        &tree,
                        &sink,
                        &self.theme,
                        &mut nav,
                        None,
                    ))),
            );
        }
        col
    }
}

impl UiEventTarget for SpacingView {
    fn on_ui_event(&mut self, _ev: UiEvent, _cx: &mut Context<Self>) {}
}

fn stack_padding_and_margin() {
    let left = vstack(json!({}), json!([card("左边的容器")]));
    let samples = vec![
        Sample {
            label: "不写 padding / margin".into(),
            tree: vstack(json!({}), json!([card("内容")])),
        },
        Sample {
            label: "padding: 12".into(),
            tree: vstack(json!({ "padding": 12 }), json!([card("内容")])),
        },
        Sample {
            label: "padding: true（跟宿主主题）".into(),
            tree: vstack(json!({ "padding": true }), json!([card("内容")])),
        },
        Sample {
            label: "margin: 8".into(),
            tree: vstack(json!({ "margin": 8 }), json!([card("内容")])),
        },
        Sample {
            label: "margin: true（跟宿主主题）".into(),
            tree: vstack(json!({ "margin": true }), json!([card("内容")])),
        },
        Sample {
            label: "padding: true + margin: true".into(),
            tree: vstack(
                json!({ "padding": true, "margin": true }),
                json!([card("内容")]),
            ),
        },
        Sample {
            label: "相邻两个容器，左边 padding: 16".into(),
            tree: json!({
                "type": "hstack",
                "gap": 0,
                "children": [
                    vstack(json!({ "padding": 16 }), json!([card("左")])),
                    left,
                ],
            }),
        },
        Sample {
            label: "相邻两个容器，左边 margin: 16".into(),
            tree: json!({
                "type": "hstack",
                "gap": 0,
                "children": [
                    vstack(json!({ "margin": 16 }), json!([card("左")])),
                    left,
                ],
            }),
        },
    ];
    let mut cx = context();
    snapshot(
        &mut cx,
        size(px(900.0), px(1120.0)),
        SpacingView {
            theme: snapshot_theme(),
            samples,
        },
        "stack-padding-margin.png",
    );
}

/// 宿主界面里的扩展点：宿主自己的一块面板，插件往里注入卡片。
struct ExtensionHostView {
    bridge: UiBridge,
}

impl Render for ExtensionHostView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = self.bridge.theme();
        let cards = self.bridge.render_extension_point("home_card", window, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(20.0))
            .bg(rgb(0x141414))
            .text_color(rgb(theme.text))
            .child("宿主界面里的扩展点 home_card（插件注入的卡片）")
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .bg(rgb(0x1B1B1B))
                    .border_1()
                    .border_color(rgb(theme.hairline))
                    .child(div().flex_1().min_h_0().child(cards)),
            )
    }
}

impl UiEventTarget for ExtensionHostView {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        self.bridge.dispatch_standard(ev, cx);
    }
}

fn extension_point() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("home_card", "panel");
    host.load_source(
        "id = \"cards\"\nname = \"cards\"\npermissions = [\"panel\"]\n",
        r#"
fn plugin_init() {
    register_extension("home_card", "status", "render_status", #{});
    register_extension("home_card", "broken", "render_broken", #{});
    register_extension("home_card", "actions", "render_actions", #{});
}
fn render_status() {
    #{ type: "vstack", gap: 6, padding: true, children: [
        #{ type: "text", text: "状态卡片", strong: true },
        #{ type: "text", text: "由插件注入，padding: true", muted: true },
    ] }
}
fn render_broken() { throw "这条故意出错"; }
fn render_actions() {
    #{ type: "vstack", gap: 8, padding: 12, margin: true, children: [
        #{ type: "text", text: "操作卡片", strong: true },
        #{ type: "hstack", gap: 8, children: [
            #{ type: "button", id: "ok", label: "确定", kind: "primary" },
            #{ type: "button", id: "cancel", label: "取消" },
        ] },
    ] }
}
"#,
    )
    .expect("加载快照插件");
    let bridge = UiBridge::new(host, snapshot_theme());
    let mut cx = context();
    snapshot(
        &mut cx,
        size(px(680.0), px(520.0)),
        ExtensionHostView { bridge },
        "extension-point.png",
    );
}

/// 插件面板放进 portal：左、右、下各一块，中间是宿主自己的内容加一块
/// 扩展点。看的是页签行、停靠区和插件内容的配色合不合。
struct PortalHostView {
    bridge: UiBridge,
    portal: Option<pluginkit_gpui::portal::Portal>,
    panels: Option<pluginkit_gpui::PluginPanels<PortalHostView>>,
}

impl Render for PortalHostView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let panels = self.panels.get_or_insert_with(|| {
            pluginkit_gpui::PluginPanels::new("snapshot-plugin-panel", &this)
        });
        let portal = self
            .portal
            .get_or_insert_with(|| {
                let palette = pluginkit_gpui::portal_palette(&self.bridge.theme());
                let portal = pluginkit_gpui::portal::Portal::new("snapshot", palette, window, cx);
                let center = cx.new(|cx| {
                    pluginkit_gpui::HostPanel::new(
                        "snapshot-center",
                        "主内容",
                        &this,
                        |bridge, window, cx| bridge.render_extension_point("home_card", window, cx),
                        cx,
                    )
                });
                portal.set_center(
                    pluginkit_gpui::portal::PortalLayout::single(center),
                    window,
                    cx,
                );
                panels.register(&portal, cx);
                portal
            })
            .clone();
        panels.sync(&self.bridge, &portal, window, cx);
        div().size_full().child(portal.view())
    }
}

impl UiEventTarget for PortalHostView {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        self.bridge.dispatch_standard(ev, cx);
    }
}

impl pluginkit_gpui::HostView for PortalHostView {
    fn bridge(&self) -> &UiBridge {
        &self.bridge
    }
    fn bridge_mut(&mut self) -> &mut UiBridge {
        &mut self.bridge
    }
}

fn portal_panels() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("home_card", "panel");
    for (id, name) in [
        ("library", "游戏库"),
        ("tasks", "下载任务"),
        // 右区的两页：后登记的是当前页，这里没有事件循环，换不了页
        ("broken", "坏插件"),
        ("cover", "封面详情"),
    ] {
        host.load_source(
            &format!("id = \"{id}\"\nname = \"{name}\"\npermissions = [\"panel\"]\n"),
            match id {
                "library" => {
                    r#"
fn plugin_init() { register_panel("main", "render", "left"); }
fn render() {
    let n = 128;
    #{ type: "vstack", gap: 10, padding: 12, children: [
        #{ type: "text", text: "最近玩过", strong: true },
        #{ type: "card", children: [
            #{ type: "item", id: "game-1", children: [
                #{ type: "text", text: "星之卡比" },
                #{ type: "chip", text: "动作" },
            ] },
            #{ type: "item", id: "game-2", children: [
                #{ type: "text", text: "塞尔达传说" },
                #{ type: "chip", text: "冒险", tone: "accent" },
            ] },
        ] },
        #{ type: "hstack", gap: 8, children: [
            #{ type: "button", id: "rescan", label: "重新扫描", kind: "primary" },
            #{ type: "button", id: "open", label: "打开目录" },
        ] },
        #{ type: "progress", id: "disk", value: 0.62, label: "磁盘已用 " + n + " GB" },
    ] }
}
"#
                }
                "cover" => {
                    r#"
fn plugin_init() { register_panel("main", "render", "right"); }
fn render() {
    #{ type: "vstack", gap: 10, padding: 12, children: [
        #{ type: "text", text: "封面详情", strong: true },
        #{ type: "vstack", gap: 6, padding: true, children: [
            #{ type: "text", text: "标题", muted: true },
            #{ type: "input", id: "title", value: "星之卡比 Wii 豪华版", placeholder: "标题" },
        ] },
        #{ type: "vstack", gap: 6, padding: true, children: [
            #{ type: "text", text: "评分", muted: true },
            #{ type: "slider", id: "rating", value: 4, min: 0, max: 5 },
        ] },
        #{ type: "toggle", id: "favorite", label: "收藏", checked: true },
        #{ type: "select", id: "region", label: "区域", value: "ntsc",
            options: [#{ value: "ntsc", label: "NTSC" }, #{ value: "pal", label: "PAL" }] },
    ] }
}
"#
                }
                "tasks" => {
                    r#"
fn plugin_init() { register_panel("main", "render", "bottom"); }
fn render() {
    #{ type: "vstack", gap: 6, padding: true, children: [
        #{ type: "text", text: "3 个任务排队中，1 个正在下载（36.2 MB/s）" },
        #{ type: "progress", id: "t1", value: 0.47, label: "银河战士.zip · 47%" },
    ] }
}
"#
                }
                _ => {
                    r#"
fn plugin_init() { register_panel("main", "render", "right"); }
fn render() { throw "这条故意出错，只占自己的页签"; }
"#
                }
            },
        )
        .expect("加载快照插件");
    }
    host.load_source(
        "id = \"cards\"\nname = \"状态卡片\"\npermissions = [\"panel\"]\n",
        r#"
fn plugin_init() { register_extension("home_card", "status", "render_status", #{}); }
fn render_status() {
    #{ type: "vstack", gap: 6, padding: true, children: [
        #{ type: "text", text: "状态卡片", strong: true },
        #{ type: "text", text: "由插件注入到宿主自己的那一页", muted: true },
    ] }
}
"#,
    )
    .expect("加载快照插件");
    let bridge = UiBridge::new(host, snapshot_theme());
    let mut cx = context();
    let root = cx.new(|_| PortalHostView {
        bridge,
        portal: None,
        panels: None,
    });
    let handle = cx
        .open_window(size(px(1100.0), px(700.0)), |_, _| root.clone())
        .expect("打开无头窗口");
    // 第一帧里宿主才建 portal，画两帧才稳
    for _ in 0..2 {
        cx.update_window(handle.into(), |_, window, cx| {
            let _ = window.draw(cx);
        })
        .expect("绘制一帧");
    }
    let image = cx
        .capture_screenshot(handle.into())
        .expect("离屏渲染不可用");
    let path = snapshot_dir().join("portal.png");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image.save(&path).expect("写 PNG");
    println!("快照: {}", path.display());
}

/// 扩展点的页签组：每条贡献一页，看页签行、内容框和插件内容合不合。
struct TabsHostView {
    bridge: UiBridge,
    tabs: Entity<pluginkit_gpui::ExtensionTabs<TabsHostView>>,
}

impl Render for TabsHostView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.tabs.clone())
    }
}

impl UiEventTarget for TabsHostView {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        self.bridge.dispatch_standard(ev, cx);
    }
}

impl pluginkit_gpui::HostView for TabsHostView {
    fn bridge(&self) -> &UiBridge {
        &self.bridge
    }
    fn bridge_mut(&mut self) -> &mut UiBridge {
        &mut self.bridge
    }
}

fn extension_tabs() {
    let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
    host.register_extension_kind("settings_section", "panel");
    host.load_source(
        "id = \"tools\"\nname = \"工具箱\"\npermissions = [\"panel\"]\n",
        r#"
fn plugin_init() {
    register_extension("settings_section", "general", "render_general", #{ label: "通用" });
    register_extension("settings_section", "hotkeys", "render_hotkeys", #{});
    register_extension("settings_section", "", "render_about", #{});
}
fn render_general() {
    #{ type: "vstack", gap: 10, padding: true, children: [
        #{ type: "text", text: "通用", strong: true },
        #{ type: "toggle", id: "auto", label: "启动时自动扫描", checked: true },
        #{ type: "slider", id: "volume", value: 30, min: 0, max: 100 },
        #{ type: "button", id: "rescan", label: "重新扫描", kind: "primary" },
    ] }
}
fn render_hotkeys() {
    #{ type: "vstack", gap: 8, padding: true, children: [
        #{ type: "text", text: "快捷键", strong: true },
    ] }
}
fn render_about() { #{ type: "text", text: "关于" } }
"#,
    )
    .expect("加载快照插件");
    let bridge = UiBridge::new(host, snapshot_theme());
    let mut cx = context();
    let handle = cx
        .open_window(size(px(680.0), px(420.0)), |_, cx| {
            let bridge = bridge;
            cx.new(|cx| {
                let this = cx.entity();
                let palette = pluginkit_gpui::portal_palette(&bridge.theme());
                let tabs = cx.new(|cx| {
                    pluginkit_gpui::ExtensionTabs::new("settings_section", palette, &this, cx)
                });
                TabsHostView { bridge, tabs }
            })
        })
        .expect("打开无头窗口");
    for _ in 0..2 {
        cx.update_window(handle.into(), |_, window, cx| {
            let _ = window.draw(cx);
        })
        .expect("绘制一帧");
    }
    let image = cx
        .capture_screenshot(handle.into())
        .expect("离屏渲染不可用");
    let path = snapshot_dir().join("extension-tabs.png");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    image.save(&path).expect("写 PNG");
    println!("快照: {}", path.display());
}

fn main() {
    // 平时的 cargo test 不出图；带了 --ignored（或 --include-ignored）才跑
    let wanted = std::env::args().skip(1).any(|arg| {
        arg == "--ignored" || arg == "--include-ignored" || arg.starts_with("--ignored=")
    });
    if !wanted {
        println!("快照已跳过；出图用：cargo test -p pluginkit-gpui --test snapshots -- --ignored");
        return;
    }
    stack_padding_and_margin();
    extension_point();
    portal_panels();
    extension_tabs();
}
