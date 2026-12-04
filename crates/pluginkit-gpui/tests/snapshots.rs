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
    AppContext, Context, HeadlessAppContext, IntoElement, ParentElement, Pixels, Render, Size,
    Styled, Window, div, px, rgb, size,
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
}
