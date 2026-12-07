# pluginkit-gpui

**pluginkit-gpui** binds [pluginkit](https://crates.io/crates/pluginkit) to GPUI. A plugin never touches a gpui handle: its render function returns a UI *description tree* (a plain Rhai object map), and `UiBridge` turns that tree into gpui elements and reports interactions back to the plugin's `ui_event` hook.

- `UiBridge`: renders plugin panels, modals and pages, and dispatches control events.
- Description-tree protocol: stacks, text, buttons, toggles, selects, inputs, sliders, lists, grids, tabs, images, progress, and host-private `x_*` nodes.
- Docked layout with left, right and bottom zones, plugin menus, a log view, and an optional system-tray bridge.
- A table of focusable controls, for gamepad and keyboard navigation.

```toml
[dependencies]
pluginkit = "0.3"
pluginkit-gpui = "0.3"  # add features = ["tray"] for the system-tray bridge
```

The full documentation below is in Chinese.

---

## 描述树协议

插件脚本不碰 gpui 句柄，沙箱边界就是描述树能表达的内容。渲染函数返回一棵树，每个节点是 `#{ type: "...", ...属性 }`，布局节点用 `children` 嵌套：

| 类别 | 节点 |
| --- | --- |
| 布局 | `vstack`、`hstack`、`list`、`grid`、`scroll`、`spacer`、`divider` |
| 展示 | `text`、`card`、`chip`、`chip_row`、`icon`、`image`、`progress` |
| 控件 | `button`、`toggle`、`select`、`input`、`text_area`、`slider`、`item`、`tabs` |
| 宿主私有 | `x_` 前缀的任意类型名，由宿主登记的渲染闭包处理 |

- 可交互的控件必须带 `id`，事件靠它定位。
- `vstack` / `hstack` 可以带 `padding`（内边距）和 `margin`（外边距）：数字是四边各留的像素数，`true` 表示用宿主主题的标准值（`Theme.padding`、`Theme.margin`，缺省都是 8）。不写、`false`、`null` 都是没有，已有的插件界面不变。宿主改这两个档就能统一调整所有要了标准值的插件界面，脚本自己给数字的以脚本为准。容器自己没有背景，单看一个容器时两者观感相同；挨着别的容器时，`padding` 让内容往里缩，`margin` 让整个容器和邻居隔开。
- 未知的 `type` 算插件错误：面板原位显示错误信息，也写进插件日志，`error_for` 可以取到。
- 渲染函数在熔断窗口内出错达到阈值（默认 60 秒内 5 次），只有这个面板、modal 或页面熔断：原位显示「已熔断」，不再执行脚本，同插件的其他界面和命令照常。宿主用 `PluginHost::clear_tripped` 让它重试。
- 控件事件回投给所在面板、modal 或页面**归属的插件**用 `register_hook("ui_event", …)` 登记的函数，别的插件收不到。参数是 `#{ panel, control, kind: #{ kind, value }, data }`：`panel` 是所在面板、modal 或页面的 id，`control` 是控件 id，`kind.kind` 是 `"Click"`、`"Toggle"`、`"Change"` 或 `"Slide"`，后三种在 `kind.value` 里带新值；控件声明了 `data` 属性时原样带回。
- 宿主用 `dispatch_standard` 回投事件时，带 `opens_modal` 的按钮被桥直接拦截去开 modal，不进 `ui_event`；id 为 `__close` 的控件关闭所在的 modal。
- `image` 的 `path` 只能是插件自己文件沙箱里的文件（相对名或沙箱内的绝对路径），或宿主用 `PluginHost::set_image_roots` 放行的目录里的文件。其余路径画「图片不可用」，插件日志里告警一次。
- 宿主在 `pluginkit-host.toml` 的 `[[ui_nodes]]` 里给 `x_*` 控件声明了 `permission` 时，没有该权限的插件发这个节点会画占位（文案写明缺哪个权限），不进宿主的渲染闭包。

## 脚本侧

示例插件 `demo-tools` 的节选，清单里申请了 `panel`、`hooks`、`storage` 等权限：

```rhai
fn plugin_init() {
    register_panel("tools", "render", "right");   // id、渲染函数、默认停靠区
    register_hook("ui_event", "on_ui_event");     // 控件事件的回投入口
    storage_set("count", 0);
    storage_set("auto", false);
}

// 渲染：每次状态变化后宿主重新调用，返回描述树。
fn render() {
    #{
        type: "vstack",
        gap: 10,
        children: [
            #{ type: "text", text: "计数：" + storage_get("count") },
            #{ type: "hstack", gap: 8, children: [
                #{ type: "button", id: "inc", label: "+1", kind: "primary" },
                #{ type: "button", id: "dec", label: "-1" },
            ]},
            #{ type: "toggle", id: "auto", label: "自动模式", checked: storage_get("auto") },
        ],
    }
}

fn on_ui_event(ev) {
    let ctl = ev.control;
    let k = ev.kind.kind;
    if k == "Click" {
        if ctl == "inc" {
            bump(1);
        } else if ctl == "dec" {
            bump(-1);
        }
    } else if k == "Toggle" {
        storage_set("auto", ev.kind.value);
    }
}

fn bump(delta) {
    let n = storage_get("count") + delta;
    storage_set("count", n);
    n;
}
```

## 宿主接入

接入分三步：根视图实现 `UiEventTarget`，建 `UiBridge` 并加载插件，渲染时调用桥的入口。事件回投后桥会调用 `cx.notify()`，宿主随之重绘并重新调用渲染函数，新的描述树就带上了改过的状态。

```rust,ignore
use std::sync::Arc;
use gpui_kit::{Context, IntoElement, ParentElement, div};
use pluginkit::{BreakerConfig, PluginHost, SandboxPolicy};
use pluginkit_gpui::{
    LogsView, NodeCtx, PanelDockState, Theme, UiBridge, UiEvent, UiEventTarget, render_docked,
};

// 根视图：持有桥、停靠布局的状态和日志视图。
struct AppView {
    bridge: UiBridge,
    dock: PanelDockState,
    logs: LogsView,
}

// 根视图实现 UiEventTarget：控件事件统一交给 dispatch_standard。
impl UiEventTarget for AppView {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        self.bridge.dispatch_standard(ev, cx);
    }
}

// 建桥：一个目录一个插件，plugin.kdl + main.rhai
let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
host.load_dir(std::path::Path::new("examples/plugins/demo-tools")).expect("加载插件");
let mut bridge = UiBridge::new(host, Theme::default());

// 宿主私有控件：插件树里写 x_demo_badge，由宿主闭包渲染。
bridge.set_node_renderer(
    "x_demo_badge",
    Arc::new(|ctx: &mut NodeCtx<'_>| {
        let label = ctx
            .attrs
            .get("label")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("badge")
            .to_owned(); // 节点属性是借来的，带出闭包前先转成拥有的字符串
        Some(div().child(label).into_any_element())
    }),
);
```

渲染在宿主视图的 `Render::render` 里进行。下面的入口都要 `&mut Window` 和 `Context<V>`，跟其他 GPUI 绘制代码一样在主线程的渲染回调里调用。有帧循环的宿主每帧泵一次后台任务，结果才会回投给脚本的 `on_task_done`：

```rust,ignore
self.bridge.host.poll_tasks();
self.logs.push(self.bridge.host.take_logs());
let panels = self.bridge.panels();
let content = render_docked(
    &mut self.bridge,
    &self.dock,          // 三区的尺寸和开合，宿主持有
    &panels,
    Some(&self.logs),    // LogsView；传 None 则底区没有「插件日志」tab
    center,              // 宿主自己的主内容
    window,
    cx,
);
```

常用的入口：

| 入口 | 作用 |
| --- | --- |
| `UiBridge::new(host, theme)` | 建桥；`bridge.host` 就是 `PluginHost` |
| `dispatch_standard(ev, cx)` | 事件回投：打开 modal、关闭 modal，其余只转给界面归属插件的 `ui_event` hook，最后 `cx.notify()` |
| `render_panel(panel, zone, window, cx)` | 渲染单个面板，整面板是一个滚动区 |
| `render_docked(bridge, state, panels, logs, center, window, cx)` | 左、右、底三区停靠壳；尺寸和开合记在 `PanelDockState`，可以用 `to_json` / `from_json` 持久化 |
| `render_modal`、`render_page` | 渲染插件声明的 modal 和整页视图，返回 `Result` |
| `render_extension_point(kind, window, cx)` | 宿主界面里的扩展点：把插件登记到这个种类的贡献排进一个滚动区，见下文 |
| `render_extension(kind, entry, window, cx)` | 扩展点的单条贡献，整条是一个滚动区 |
| `set_node_renderer(ty, renderer)` | 登记 `x_*` 私有控件的渲染闭包 |
| `set_modal_opener`、`set_modal_closer` | 打开 modal 前的确认、关闭后的收尾，都可以不设 |
| `open_modals`、`close_modal` | 读当前打开的 modal 栈、主动关闭 |
| `menu_items`、`tray_items`、`build_menu_tree` | 插件登记的菜单项变成 GPUI 菜单；动作是 `PluginMenuAction { plugin_id, fn_name }`，宿主在 `.on_action` 里调 `call_plugin_fn` |
| `LogsView::new(cap)` | 插件日志视图，每帧把 `host.take_logs()` 推进去 |
| `publish_nav_items`、`drain_nav_sink_from` | 渲染期登记的可聚焦控件表，宿主用它做手柄和方向键导航 |
| `render_surface(surface, nav, window, cx, render)` | 把一次渲染登记的可聚焦控件收进界面自己的导航表，给单独重绘的界面用，见下文 |
| `forget_plugin(plugin_id)` | 插件卸载或停用后调用，清掉它留下的控件状态 |
| `set_render_timeout` | 渲染调用单独的墙钟时间片；不设就用 `SandboxPolicy::call_timeout` |
| `Theme::default()`、`dark()`、`light()`，`set_theme` | 配色、圆角和间距档位，含 `padding`（容器写 `"padding": true` 时用的标准留白）；不绑定主题库，换主题不用重建桥 |

### 宿主界面里的扩展点

停靠区之外，宿主可以做自己界面里的扩展点，让插件往里注入内容。宿主先登记一个扩展点种类（写在 `pluginkit-host.toml` 的 `[[extension_kinds]]` 里，或调 `register_extension_kind`），插件在 `plugin_init` 里登记自己的贡献：

```rhai
register_extension("settings_section", "general", "render_general", #{});
//                                   种类              登记 id   渲染函数    opts
```

宿主把返回的元素放进自己界面的任意位置，放在高度受限的容器里才会滚动：

```rust,ignore
div().flex_1().min_h_0().child(self.bridge.render_extension_point("settings_section", window, cx))
```

- 贡献按登记顺序从上到下排列，整个扩展点是一个滚动区。没有插件登记时返回空元素，不占地方。
- 每条贡献的渲染函数无参调用，返回一棵描述树。出错只在那一条的位置显示原因并写进插件日志，连错只熔断这一条，其余照常。
- 贡献里的控件事件照常回投 `ui_event`，`panel` 是 `<种类>/<插件 id>/<登记 id>`。
- 导航登记表不在这里发布：宿主在同一帧的末尾调 `publish_nav_items`（同页面、modal）。
- `opts` 只在登记时按种类的 schema 校验，渲染时不会传给函数；要给渲染函数带数据，把数据写进插件自己的存储，或直接用 `render_scrolled_fn` 指定函数和入参。

### 插件面板放进 portal

`render_docked` 的三区是固定的。想让插件面板由用户自己排，就用 [anycms-gpui](https://crates.io/crates/anycms-gpui) 的 portal：面板各成一页，页签可以拖着换组、分割、调大小，排布能存能取。插件的脚本不用改，还是 `register_panel(id, fn, zone)`，`zone` 决定面板一开始放在左、右、下哪条停靠区。

宿主视图多实现一个 `HostView`，再持有一份 `PluginPanels`，每帧渲染时对一次账：

```rust,ignore
use pluginkit_gpui::portal::{self, HostPanel, PluginPanels};
use pluginkit_gpui::HostView;

struct AppView {
    bridge: UiBridge,
    portal: Option<portal::Portal>,
    panels: Option<PluginPanels<AppView>>,
}

impl HostView for AppView {
    fn bridge(&self) -> &UiBridge { &self.bridge }
    fn bridge_mut(&mut self) -> &mut UiBridge { &mut self.bridge }
}

impl Render for AppView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity();
        let panels = self.panels.get_or_insert_with(|| PluginPanels::new("app-plugin-panel", &this));
        let portal = self.portal.get_or_insert_with(|| {
            let portal = portal::open("main", &self.bridge.theme(), window, cx);
            // 中间是宿主自己的内容：HostPanel 里可以放扩展点
            let center = cx.new(|cx| HostPanel::new(
                "app-center", "主内容", &this,
                |bridge, window, cx| bridge.render_extension_point("home_card", window, cx),
                cx,
            ));
            portal.set_center(portal::PortalLayout::single(center), window, cx);
            HostPanel::register("app-center", "主内容", &this, /* 同上的闭包 */, &portal, cx);
            panels.register(&portal, cx);
            portal
        }).clone();
        panels.sync(&self.bridge, &portal, window, cx);
        div().size_full().child(portal.view())
    }
}
```

- 面板和宿主内容都是在自己的更新里借宿主视图渲染的：插件函数、控件实体、事件回投和宿主自己渲染时一样，宿主的 `on_ui_event` 照常收到事件。宿主视图重绘时它们跟着重绘。
- `PluginPanels::new` 的名字是存盘的排布里认插件面板用的，一个应用里建了几套就各起一个。`register` 让 `portal.load` 认得它们，要在 `load` 之前调一次；宿主自己的内容用 `HostPanel::register`。
- 面板跟着登记走，不能在页签上关掉：停用或卸载插件，下一帧它就离开排布。插件已经不在了的页签，载入旧排布时会被拿掉。
- `HostPanel::borrow` / `HostPanel::register_borrow` 是另一种画法：把整个宿主视图借给闭包，要用宿主自己的状态画时用这个。这时调桥的渲染入口登记的可聚焦控件进宿主本帧的表，要自己 `publish_nav_items`；想收进这一页自己的表，用 `render_surface` 配 `host_surface(name)`。
- `PluginPanels::get(plugin_id, panel_id)`、`PluginPanels::at(panel_id)` 取面板的视图，想把它选到前面或挪个地方时交给 portal。
- 手柄导航：单独重绘的界面各有一份导航表，并进 `nav_items` 的表尾——宿主内容（`HostPanel`）排最前，其余按左、中、右、下的区域，同一区域里停靠区自己的部件排在面板前面。页签切走，它的条目就摘掉。宿主盖了一层自己发布导航表的整页（插件 Page）时调 `hide_surfaces` 把它们收起来，整页关了再 `show_surfaces`。
- 用 `portal::open(id, &theme, window, cx)` 建 portal：调色板由 `portal_palette` 从 `Theme` 换算，页签行是下划线样式，页签行上没有放大按钮和浮出按钮。换主题时用 `Portal::set_palette` 重新换算一份交给 portal；要改选项，拿 `portal.options()` 当底改，别拿 `PortalOptions::default()`，那是 anycms-gpui 的默认值（凸起的页签行，带放大、浮出）。
- 停靠区自己的手柄导航：每帧 `sync` 之后调 `PluginPanels::sync_dock_nav`，每条有面板的停靠区有一项收起 / 重开，页签组里不是当前页的各有一项，归属是 `"dock"`，动作是 `NavActivate::Dock`。宿主确认时调 `PluginPanels::apply(portal, action, window, cx)`，它要窗口。

### 扩展点的页签组

竖着排不适合条目多的扩展点时，换成页签组：插件登记到这个种类的每条贡献各占一页。

```rust,ignore
use pluginkit_gpui::tabs::ExtensionTabs;

// cx 是宿主视图的 Context，this 是宿主视图的实体
let palette = pluginkit_gpui::portal_palette(&self.bridge.theme());
let sections: Entity<ExtensionTabs<AppView>> =
    cx.new(|cx| ExtensionTabs::new("settings_section", palette, &this, cx));

// 放进高度受限的容器，页里的内容才会滚动
div().flex_1().min_h_0().child(sections.clone())
```

- 页签的标题：登记时 `opts` 里的 `label`（种类的 `opts` schema 要放行这个字段），没有就是登记 id，匿名登记是插件名加序号。
- 只有当前页画在屏幕上，也只有当前页的可聚焦控件在导航表里。控件事件的 `panel` 和竖着排时一样，是 `<种类>/<插件 id>/<登记 id>`。
- 选中的页按贡献记：插件卸载之后别的页不会被选错；当前页没了就落到第一页。`select(ix, cx)` 可以由宿主选页，它不读宿主视图，在宿主自己的更新里调也行。
- 换页签行的样子用 `ExtensionTabs::style(TabVariant::Pill)`。页签行的点击和键盘操作由 anycms-gpui 的 `TabSet` 负责，它的页签和内容框不进手柄导航表。
- 宿主视图重绘时它跟着重绘。它渲染时要读宿主视图的桥，所以同样要求宿主视图实现 `HostView`。

## 托盘：`tray` feature

`tray` feature 引入 `tray-icon` 依赖，启用后多出 `TrayBridge`：

```rust,ignore
let mut tray = TrayBridge::new(&bridge.host);
// 插件装载、卸载或重载之后重建托盘菜单
tray.sync_tray(&bridge.host);
// 每帧取走点击，调用条目对应的插件函数
for a in tray.take_clicks() {
    let _ = bridge.host.call_plugin_fn(&a.plugin_id, &a.fn_name, &[]);
}
```

macOS 上托盘必须在主线程构建。

## 示例与测试

在仓库根目录运行：

```sh
cargo run -p pluginkit-gpui --example plugin_demo
cargo run -p pluginkit-gpui --example plugin_demo --features tray
cargo test -p pluginkit-gpui
```

示例宿主 `plugin_demo` 的插件区是一块 portal：中间是宿主自己的内容（一块扩展点和一个扩展点的页签组 `settings_section`），底下那条停靠区放着插件日志，插件面板按 zone 停靠在左、右、下，可以拖着页签换组、分割。它自带两个插件：`demo-tools` 是全控件交互面板，`bad-plugin` 故意出错，演示错误占位和熔断；两个插件都往页签组里放了页，`bad-plugin` 的那一页出错，只占它自己的页签。宿主的主内容区里放了一个扩展点 `home_card`：`demo-tools` 往里注入一张计数卡片（`padding: 12`），`bad-plugin` 注入的那条出错，只占它自己的位置；`demo-tools` 的左区面板用了 `padding: true`，留白跟宿主主题走（示例里定为 12）。测试使用 GPUI 无头测试窗口绘制并注入真实的鼠标事件，面向 macOS，其他平台没有验证过。

## 依赖

依赖 `pluginkit`、[gpui-kit](https://crates.io/crates/gpui-kit) 0.12 和 [anycms-gpui](https://crates.io/crates/anycms-gpui) 0.1（portal）。控件用 gpui-kit 的组件渲染，`gpui_kit::*` 就是 GPUI。`Theme` 是本 crate 自己的配色结构体，经 `UiBridge::new` 或 `set_theme` 注入。

脚本里的 `ui_toast`、`ui_open_modal`、`ui_refresh` 走 pluginkit 的 `UiDelegate`，要宿主自己实现并 `set_ui_delegate`，这个 crate 不代劳。toast 按钮点击用 `host.call_hook_to(plugin_id, "toast_action", …)` 回投，不要广播。

## 许可

MIT OR Apache-2.0。
