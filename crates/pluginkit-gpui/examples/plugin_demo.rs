//! plugin-demo：P2 验收 example app（M4 modal/菜单/tray 桥、M5 异步任务）。
//!
//! 布局：左侧固定管理面板 + 右侧一块 portal：中间是宿主自己的内容（一块
//! 扩展点 + 一个扩展点的页签组），插件面板按 zone 停靠在左、右、下，页签
//! 可以拖着换组、分割、浮出窗口；
//! 插件可注入原生菜单条目（宿主可给条目配快捷键）、tray 菜单、
//! modal（宿主 overlay 渲染描述树）；耗时任务经 task_run 后台执行，
//! poll_tasks 回投 on_task_done。notify 监听脚本变化热重载；坏插件演示熔断。
//!
//! 运行：cargo run -p pluginkit-gpui --example plugin_demo
//! 带 tray：cargo run -p pluginkit-gpui --example plugin_demo --features tray
//! 自动化验收：PLUGIN_DEMO_AUTOTEST=1 cargo run … --example plugin_demo
//! （定时注入真实 UI 事件路径，状态写 /tmp/plugin_demo_state.json）

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use gpui_kit::component::button::Button;
use gpui_kit::component::resizable::{h_resizable, resizable_panel};
use gpui_kit::component::theme::{Theme as ComponentTheme, ThemeMode};
use gpui_kit::{
    App, AppContext, Context, Entity, FocusHandle, Focusable, InteractiveElement, IntoElement,
    KeyBinding, Menu, MenuItem, MouseButton, ParentElement, Render, SharedString,
    StatefulInteractiveElement, Styled, Window, actions, div, px, rgb, rgba,
};
use pluginkit::{BreakerConfig, PluginHost, PluginState, SandboxPolicy, TaskRunner};
use pluginkit_gpui::portal::{
    DockPlacement, HostPanel, PluginPanels, Portal, PortalDock, PortalLayout,
};
use pluginkit_gpui::render::UiEventTarget;
use pluginkit_gpui::{ExtensionTabs, HostView, Theme, UiBridge, UiEvent, UiEventKind};

/// 存盘的排布里认插件面板用的名字。
const PLUGIN_PANEL: &str = "demo-plugin-panel";

actions!(plugin_demo, [Quit, ReloadAll, CloseModal]);

/// 插件根目录（随 crate 仓库走，便于开发期改脚本）。
const PLUGINS_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/plugins");
/// 安装包投递目录：丢入 *.zip 即安装（在线安装演示），装完移入 installed/。
const INBOX_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/examples/plugins-inbox");

/// 示例宿主主题（roadmap §4.2）：在默认主题上把标准留白定成 12——插件容器
/// 写 "padding": true 时用这个值，宿主改这里就统一改了。
/// Theme 含 Option<String> 不能 const，用 LazyLock 静态。
static THEME: std::sync::LazyLock<Theme> = std::sync::LazyLock::new(|| Theme {
    padding: 12.0,
    ..Theme::default()
});

fn hairline() -> gpui_kit::Rgba {
    rgba(THEME.hairline_rgba())
}

/// 示例任务执行器：模拟慢速网络抓取（真实场景用 reqwest 等）。
/// Err 已升为 serde_json::Value（结构化错误）：字符串错误经 .into() 包成
/// JSON string，插件脚本侧 res.error 双形态兼容。
struct FakeFetch;
impl TaskRunner for FakeFetch {
    fn run(
        &self,
        kind: &str,
        payload: &serde_json::Value,
    ) -> Result<serde_json::Value, serde_json::Value> {
        match kind {
            "fake-fetch" => {
                std::thread::sleep(std::time::Duration::from_millis(900));
                Ok(serde_json::json!({
                    "url": payload.get("url").cloned().unwrap_or(serde_json::json!("")),
                    "title": "示例页面（假数据）",
                    "bytes": 1024,
                }))
            }
            _ => Err(format!("未知任务类型 {kind:?}").into()),
        }
    }

    fn supports(&self, kind: &str) -> bool {
        kind == "fake-fetch"
    }
}

struct AppView {
    bridge: UiBridge,
    focus: FocusHandle,
    /// plugin_id → 插件目录（热重载时重读 entry）。
    dirs: HashMap<String, PathBuf>,
    /// 活动日志（热重载/启停/任务等宿主动作）。
    activity: Vec<String>,
    /// 插件装卸/重载后需重建原生菜单。
    menus_dirty: bool,
    /// 插件面板和宿主内容所在的区域，第一帧渲染时建（要有窗口）。
    portal: Option<Portal>,
    /// 插件面板的对账：新登记的放进 portal，撤掉的拿掉。
    panels: Option<PluginPanels<AppView>>,
    /// 扩展点 `settings_section` 的页签组（每条贡献一页）。和日志一样：
    /// 页里渲染时借的是宿主视图，拿不到宿主的字段，握一份共享引用；
    /// 第一帧才有宿主视图的实体，所以先空着。
    settings: Rc<RefCell<Option<Entity<ExtensionTabs<AppView>>>>>,
    /// 插件日志视图（devtools：portal 底下那条停靠区里的一页）。
    logs: Rc<pluginkit_gpui::LogsView>,
    /// tray 桥（feature = "tray" 时构建；无条目/构建失败时是空桥）。
    #[cfg(feature = "tray")]
    tray: pluginkit_gpui::TrayBridge,
}

fn load_all(host: &mut PluginHost) -> Vec<(String, PathBuf)> {
    let mut loaded = Vec::new();
    let Ok(entries) = std::fs::read_dir(PLUGINS_DIR) else {
        return loaded;
    };
    for e in entries.flatten() {
        let dir = e.path();
        if !pluginkit::MANIFEST_FILES
            .iter()
            .any(|name| dir.join(name).exists())
        {
            continue;
        }
        match host.load_dir(&dir) {
            Ok(id) => loaded.push((id, dir)),
            Err(err) => eprintln!(
                "插件 {:?} 加载失败: {err}",
                dir.file_name().unwrap_or_default()
            ),
        }
    }
    loaded
}

impl AppView {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let host = PluginHost::new(SandboxPolicy::default(), BreakerConfig::default());
        let mut bridge = UiBridge::new(host, THEME.clone());
        bridge.host.set_task_runner(Arc::new(FakeFetch));
        // 事件泵内建（roadmap §4.3）：opener/closer 各注册一个闭包即可，
        // OpenModal / __close / modal_closed / ui_event 转投全在桥内。
        // 注意闭包在视图 update 上下文里被调，不能再入视图更新。
        bridge.set_modal_opener(Box::new(|modal_id| {
            eprintln!("modal 打开请求: {modal_id}");
            true
        }));
        bridge.set_modal_closer(Box::new(|modal_id| {
            eprintln!("modal 已关闭: {modal_id}（宿主收尾点）");
        }));
        // 渲染器注册表演示（roadmap §4.1）：插件树里写 x_demo_badge 节点，
        // 由宿主闭包渲染——插件只见数据协议，不见 gpui。
        bridge.set_node_renderer(
            "x_demo_badge",
            Arc::new(|ctx: &mut pluginkit_gpui::NodeCtx<'_>| {
                let label = ctx
                    .attrs
                    .get("label")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or("badge");
                let color = ctx
                    .attrs
                    .get("color")
                    .and_then(serde_json::Value::as_u64)
                    .unwrap_or(0x4C8DFF) as u32;
                Some(
                    div()
                        .px(px(8.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .text_size(px(10.0))
                        .text_color(rgb(0xFFFFFF))
                        .bg(rgb(color))
                        .child(format!("{label}（宿主渲染）"))
                        .into_any_element(),
                )
            }),
        );
        // 宿主界面里的扩展点：种类要先于插件加载登记，插件在 plugin_init
        // 里用 register_extension 登记自己的贡献。home_card 在主内容区竖着排
        // （render_extension_point）；settings_section 是一个页签组，每条贡献
        // 一页（ExtensionTabs）。
        bridge.host.register_extension_kind("home_card", "panel");
        bridge
            .host
            .register_extension_kind("settings_section", "panel");
        let loaded = load_all(&mut bridge.host);

        // 插件菜单键位（roadmap §4.6，宿主 opt-in）：按 path 配键，桥在
        // bind_menu_keys 里与 keymap 查重（撞宿主键位会 warn 并跳过）。
        // 这是 demo 示例：给「计数器/清零」配 cmd-alt-c（避开宿主的
        // cmd-r / escape）。
        bridge.set_menu_keybinding("插件注入/计数器/清零", "cmd-alt-c");

        // tray 桥（feature = "tray"）：无条目或构建失败仅空桥，不阻塞
        #[cfg(feature = "tray")]
        let tray = pluginkit_gpui::TrayBridge::new(&bridge.host);

        // notify 文件监听：脚本变化 → 队列 → UI 轮询热重载（M3）
        let (tx, rx) = std::sync::mpsc::channel();
        use notify::Watcher;
        let mut watcher =
            notify::recommended_watcher(move |res: Result<notify::Event, notify::Error>| {
                if let Ok(ev) = res {
                    for p in ev.paths {
                        if p.extension().is_some_and(|e| e == "rhai") {
                            let _ = tx.send(p);
                        }
                    }
                }
            })
            .expect("notify 初始化失败");
        watcher
            .watch(Path::new(PLUGINS_DIR), notify::RecursiveMode::Recursive)
            .expect("watch 失败");
        std::mem::forget(watcher); // 应用生命周期内存活

        // 统一 200ms 轮询：脚本变更 / tray 点击 / 任务完成
        let file_rx = Arc::new(Mutex::new(rx));
        let file_rx2 = Arc::clone(&file_rx);
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(200))
                    .await;
                let mut dirty = Vec::new();
                {
                    let rx = file_rx2.lock().unwrap();
                    while let Ok(p) = rx.try_recv() {
                        dirty.push(p);
                    }
                }
                let Ok(()) = this.update(cx, |view, cx| {
                    if !dirty.is_empty() {
                        view.apply_changes(&dirty);
                    }
                    view.check_inbox();
                    // tray 点击：桥内已按路由表反查成 action（feature = "tray"）
                    #[cfg(feature = "tray")]
                    for a in view.tray.take_clicks() {
                        view.activity
                            .push(format!("tray: {} / {}", a.plugin_id, a.fn_name));
                        let _ = view
                            .bridge
                            .host
                            .call_plugin_fn(&a.plugin_id, &a.fn_name, &[]);
                    }
                    let outcomes = view.bridge.host.poll_tasks();
                    for o in outcomes {
                        view.activity.push(format!(
                            "任务 #{} {}（{}）",
                            o.task_id,
                            if o.ok { "完成" } else { "失败" },
                            o.kind
                        ));
                    }
                    cx.notify();
                }) else {
                    break; // 窗口已关闭
                };
            }
        })
        .detach();

        // 自动化验收钩子：注入真实 UI 事件路径（sink → 视图 → 钩子 → storage → 渲染）
        if std::env::var("PLUGIN_DEMO_AUTOTEST").is_ok() {
            let steps: Vec<(u64, UiEvent)> = vec![
                (
                    1_500,
                    UiEvent {
                        panel: "tools".into(),
                        control: "inc".into(),
                        kind: UiEventKind::Click,
                        data: None,
                    },
                ),
                (
                    3_000,
                    UiEvent {
                        panel: "tools".into(),
                        control: "open-settings".into(),
                        kind: UiEventKind::OpenModal("settings".into()),
                        data: None,
                    },
                ),
                (
                    4_500,
                    UiEvent {
                        panel: "tools".into(),
                        control: "fetch".into(),
                        kind: UiEventKind::Click,
                        data: None,
                    },
                ),
            ];
            cx.spawn_in(window, async move |this, cx| {
                for (delay_ms, ev) in steps {
                    cx.background_executor()
                        .timer(std::time::Duration::from_millis(delay_ms))
                        .await;
                    let Ok(()) = this.update(cx, |view, cx| view.on_ui_event(ev, cx)) else {
                        return;
                    };
                }
                // 等 fake-fetch（900ms）+ 轮询回投
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(3_000))
                    .await;
                let Ok(()) = this.update(cx, |view, _cx| view.dump_state()) else {
                    return;
                };
            })
            .detach();
        }

        let mut activity = vec![format!("已装载 {} 个插件", loaded.len())];
        if let Err(e) = std::fs::read_dir(PLUGINS_DIR) {
            activity.push(format!("读插件目录失败: {e}"));
        }
        Self {
            bridge,
            focus: cx.focus_handle(),
            dirs: loaded.into_iter().collect(),
            activity,
            menus_dirty: true,
            portal: None,
            panels: None,
            settings: Rc::new(RefCell::new(None)),
            logs: Rc::new(pluginkit_gpui::LogsView::new(400)),
            #[cfg(feature = "tray")]
            tray,
        }
    }

    /// inbox 轮询安装（M6）：*.zip → 校验/落盘/装载 → 移入 installed/。
    fn check_inbox(&mut self) {
        let inbox = Path::new(INBOX_DIR);
        let Ok(entries) = std::fs::read_dir(inbox) else {
            return;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.extension().is_none_or(|x| x != "zip") {
                continue;
            }
            let name = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            match self.bridge.host.install_zip(&path, Path::new(PLUGINS_DIR)) {
                Ok(id) => {
                    self.dirs
                        .insert(id.clone(), Path::new(PLUGINS_DIR).join(&id));
                    self.activity.push(format!("📦 已安装: {id}（{name}）"));
                    self.menus_dirty = true;
                }
                Err(err) => self.activity.push(format!("✗ 安装失败 {name}: {err}")),
            }
            let done = inbox.join("installed");
            let _ = std::fs::create_dir_all(&done);
            let _ = std::fs::rename(
                &path,
                done.join(format!(
                    "{}-{name}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_millis())
                        .unwrap_or(0)
                )),
            );
        }
    }

    /// 脚本文件变化 → 找到所属插件 → 热重载（坏脚本保持旧版，M3 关键语义）。
    fn apply_changes(&mut self, paths: &[PathBuf]) {
        for p in paths {
            let Some((id, dir)) = self
                .dirs
                .iter()
                .find(|(_, dir)| p.starts_with(dir))
                .map(|(id, dir)| (id.clone(), dir.clone()))
            else {
                continue;
            };
            let Some(script) = read_entry(&dir) else {
                self.activity
                    .push(format!("✗ 热重载失败: {id}（读脚本/manifest）"));
                continue;
            };
            match self.bridge.host.reload_script(&id, &script) {
                Ok(_) => {
                    self.activity.push(format!("↻ 热重载成功: {id}"));
                    self.menus_dirty = true;
                }
                Err(e) => self.activity.push(format!("✗ 热重载失败: {id} — {e}")),
            }
        }
    }

    fn reload_all(&mut self) {
        for id in self.bridge.host.plugin_ids() {
            let Some(dir) = self.dirs.get(&id).cloned() else {
                continue;
            };
            let Some(script) = read_entry(&dir) else {
                self.activity.push(format!("✗ 重载失败: {id}"));
                continue;
            };
            match self.bridge.host.reload_script(&id, &script) {
                Ok(_) => self.activity.push(format!("↻ 重载: {id}")),
                Err(e) => self.activity.push(format!("✗ 重载失败 {id}: {e}")),
            }
        }
        self.menus_dirty = true;
    }

    fn toggle_plugin(&mut self, id: &str) {
        match self.bridge.host.plugin_state(id) {
            Some(PluginState::Active) => {
                let _ = self.bridge.host.disable(id, "手动禁用");
                self.bridge.forget_plugin(id);
                self.activity.push(format!("禁用: {id}"));
            }
            Some(PluginState::Disabled { .. }) => match self.bridge.host.enable(id) {
                Ok(_) => self.activity.push(format!("启用: {id}")),
                Err(e) => self.activity.push(format!("启用失败: {id} — {e}")),
            },
            _ => {}
        }
        self.menus_dirty = true;
    }

    /// 关闭 modal（esc / backdrop / 标题条按钮）：出栈 + closer 回调 +
    /// modal_closed 钩子都在 bridge.close_modal 内建。
    fn close_modal(&mut self, modal_id: Option<String>) {
        self.bridge.close_modal(modal_id.as_deref());
    }

    /// 自动化验收：状态落盘供断言。
    fn dump_state(&self) {
        // storage 的 (plugin, key) 元组键展平成 "plugin/key" 字符串键
        let storage: serde_json::Map<String, serde_json::Value> = self
            .bridge
            .host
            .storage_snapshot()
            .into_iter()
            .map(|((p, k), v)| (format!("{p}/{k}"), v))
            .collect();
        let state = serde_json::json!({
            "activity": self.activity,
            "open_modals": self.bridge.open_modals(),
            "storage": storage,
            "plugins": self.bridge.host.plugin_ids(),
        });
        let _ = std::fs::write("/tmp/plugin_demo_state.json", state.to_string());
    }

    /// 重建原生菜单（应用菜单 + 插件注入项）。装卸/重载后调用。
    /// 插件菜单键位先于 set_menus 挂进 keymap——macOS 原生菜单的快捷键
    /// 展示读的是 keymap，反了就不显示（也不生效）。
    fn rebuild_menus(&mut self, cx: &mut Context<Self>) {
        self.bridge.bind_menu_keys(cx);
        let mut items = vec![
            MenuItem::action("重载全部 (⌘R)", ReloadAll),
            MenuItem::separator(),
            MenuItem::action("关闭弹窗 (esc)", CloseModal),
            MenuItem::separator(),
            MenuItem::action("退出", Quit),
        ];
        // 插件条目并入顶层 "插件" 菜单（树形嵌套）
        let plugin_menus = pluginkit_gpui::build_menu_tree(
            "插件注入",
            pluginkit_gpui::menu_items(&self.bridge.host),
        );
        for m in plugin_menus {
            items.push(MenuItem::submenu(m));
        }
        cx.set_menus(vec![Menu {
            name: "菜单".into(),
            items,
            disabled: false,
        }]);
        self.menus_dirty = false;
    }

    /// 左侧管理面板（在 render 内调用，可拿 cx.listener）。
    fn render_sidebar(&mut self, cx: &mut Context<Self>) -> gpui_kit::AnyElement {
        let mut col = div().flex().flex_col().gap(px(10.0)).p_3();
        col = col.child(
            div()
                .text_size(px(14.0))
                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                .child("插件"),
        );

        let ids = self.bridge.host.plugin_ids();
        if ids.is_empty() {
            col = col.child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(THEME.text_muted))
                    .child("（无已加载插件）"),
            );
        }
        for id in &ids {
            let name = self
                .bridge
                .host
                .manifest_of(id)
                .map(|m| m.name.clone())
                .unwrap_or_else(|| id.clone());
            let state = self.bridge.host.plugin_state(id);
            let state_text = match &state {
                Some(PluginState::Active) => "运行中".to_string(),
                Some(PluginState::Disabled { reason }) => format!("已停（{reason}）"),
                None => String::new(),
            };
            let is_active = matches!(state, Some(PluginState::Active));

            let mut row = div().flex().flex_col().gap(px(4.0));
            row = row.child(div().text_size(px(13.0)).child(format!("{name} ({id})")));
            if !state_text.is_empty() {
                row = row.child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(if is_active {
                            THEME.text_muted
                        } else {
                            THEME.danger
                        }))
                        .child(state_text),
                );
            }
            let id2 = id.clone();
            let id3 = id.clone();
            let mut actions_row = div().flex().flex_row().gap(px(6.0));
            actions_row = actions_row.child(
                Button::new(SharedString::from(format!("toggle-{id}")))
                    .label(if is_active { "禁用" } else { "启用" })
                    .compact()
                    .on_click(cx.listener(move |this, _: &gpui_kit::ClickEvent, _w, cx| {
                        this.toggle_plugin(&id2);
                        cx.notify();
                    })),
            );
            actions_row = actions_row.child(
                Button::new(SharedString::from(format!("reload-{id}")))
                    .label("重载")
                    .compact()
                    .on_click(cx.listener(move |this, _: &gpui_kit::ClickEvent, _w, cx| {
                        let id = id3.clone();
                        if let Some(dir) = this.dirs.get(&id).cloned()
                            && let Some(script) = read_entry(&dir)
                        {
                            match this.bridge.host.reload_script(&id, &script) {
                                Ok(_) => {
                                    this.activity.push(format!("↻ 重载: {id}"));
                                    this.menus_dirty = true;
                                }
                                Err(e) => this.activity.push(format!("✗ 重载失败 {id}: {e}")),
                            }
                        }
                        cx.notify();
                    })),
            );
            let id4 = id.clone();
            actions_row = actions_row.child(
                Button::new(SharedString::from(format!("uninstall-{id}")))
                    .label("卸载")
                    .compact()
                    .on_click(cx.listener(move |this, _: &gpui_kit::ClickEvent, _w, cx| {
                        let id = id4.clone();
                        match this.bridge.host.uninstall(&id, Path::new(PLUGINS_DIR)) {
                            Ok(_) => {
                                this.dirs.remove(&id);
                                this.activity.push(format!("卸载: {id}"));
                                this.menus_dirty = true;
                            }
                            Err(e) => this.activity.push(format!("✗ 卸载失败 {id}: {e}")),
                        }
                        cx.notify();
                    })),
            );
            row = row.child(actions_row);
            col = col.child(row);
            col = col.child(div().h(px(1.0)).w_full().bg(hairline()));
        }

        // 活动日志（最新的在上）
        let mut log_text = String::from("活动：");
        for line in self.activity.iter().rev().take(8) {
            log_text.push('\n');
            log_text.push_str(line);
        }
        col = col.child(
            div()
                .text_size(px(11.0))
                .text_color(rgb(THEME.text_muted))
                .child(log_text),
        );
        col.into_any_element()
    }
}

/// 读插件目录的入口脚本。
fn read_entry(dir: &Path) -> Option<String> {
    let (_, manifest) = pluginkit::manifest::read_dir_manifest(dir).ok()?;
    std::fs::read_to_string(dir.join(&manifest.entry)).ok()
}

impl Focusable for AppView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus.clone()
    }
}

/// 事件回环终点：一行接内建事件泵（roadmap §4.3）。
/// OpenModal 拦截 / `__close` 拦截 / modal_closed 回投 / ui_event 转投
/// 全在 `UiBridge::dispatch_standard` 里，宿主不再手写这套样板。
impl UiEventTarget for AppView {
    fn on_ui_event(&mut self, ev: UiEvent, cx: &mut Context<Self>) {
        self.bridge.dispatch_standard(ev, cx);
    }
}

/// portal 里的插件面板和宿主内容渲染时借这个视图（见 `HostView`）。
impl HostView for AppView {
    fn bridge(&self) -> &UiBridge {
        &self.bridge
    }
    fn bridge_mut(&mut self) -> &mut UiBridge {
        &mut self.bridge
    }
}

/// 中间那一页：宿主自己的内容。真实应用这里是库页 / 播放器；demo 放两样
/// 东西：一块扩展点（卡片竖着排）和一个扩展点的页签组（每条贡献一页）。
fn host_center(
    bridge: &mut UiBridge,
    settings: &Rc<RefCell<Option<Entity<ExtensionTabs<AppView>>>>>,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> gpui_kit::AnyElement {
    let cards = bridge.render_extension_point("home_card", window, cx);
    let palette = pluginkit_gpui::portal_palette(&bridge.theme());
    let this = cx.entity();
    let tabs = settings
        .borrow_mut()
        .get_or_insert_with(|| {
            cx.new(|cx| ExtensionTabs::new("settings_section", palette, &this, cx))
        })
        .clone();
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .child(
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap(px(8.0))
                .pt(px(16.0))
                .pb(px(12.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(rgb(THEME.text_muted))
                        .child("宿主主内容区"),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(THEME.text_muted))
                        .child(
                            "插件面板按 register_panel 的 zone 停靠在左、右、下：拖着页签可以换组、分割，页签行尾的按钮把它浮出成独立窗口",
                        ),
                ),
        )
        .child(
            // 放进高度受限的容器，扩展点才会滚动
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .px(px(12.0))
                .pb(px(12.0))
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(THEME.text_muted))
                        .child("宿主界面里的扩展点 home_card（插件注入的卡片，可滚动）"),
                )
                .child(div().flex_1().min_h_0().child(cards)),
        )
        .child(
            // 高度定死的容器：页签组连页签行带内容框一起占满它
            div()
                .h(px(230.0))
                .px(px(12.0))
                .pb(px(12.0))
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(rgb(THEME.text_muted))
                        .child("扩展点的页签组 settings_section（每条贡献一页）"),
                )
                .child(div().flex_1().min_h_0().child(tabs)),
        )
        .into_any_element()
}

/// 底下那条停靠区里的一页：插件日志（devtools）。
fn host_logs(
    bridge: &mut UiBridge,
    logs: &pluginkit_gpui::LogsView,
    window: &mut Window,
    cx: &mut Context<AppView>,
) -> gpui_kit::AnyElement {
    logs.render(&bridge.theme(), &cx.entity(), window, cx)
}

impl Render for AppView {
    fn render(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl gpui_kit::IntoElement {
        if self.menus_dirty {
            self.rebuild_menus(cx);
            // tray 菜单随插件装卸/重载一起热替换（feature = "tray"）
            #[cfg(feature = "tray")]
            self.tray.sync_tray(&self.bridge.host);
        }

        // 插件日志 → 面板缓冲（devtools P1-C）
        self.logs.push(self.bridge.host.take_logs());

        let this = cx.entity();
        let panels = self
            .panels
            .get_or_insert_with(|| PluginPanels::new(PLUGIN_PANEL, &this));
        // 克隆一个句柄：对 self.portal 的借用到此为止，后面还要借 self 画侧栏
        let portal = self
            .portal
            .get_or_insert_with(|| {
                let palette = pluginkit_gpui::portal_palette(&self.bridge.theme());
                let portal = Portal::new("demo", palette, window, cx);
                let settings = Rc::clone(&self.settings);
                let center = cx.new(|cx| {
                    HostPanel::new(
                        "demo-center",
                        "主内容",
                        &this,
                        move |bridge, window, cx| host_center(bridge, &settings, window, cx),
                        cx,
                    )
                });
                portal.set_center(PortalLayout::single(center), window, cx);
                // 登记了，排布存盘再载入时这两页才认得回来
                let settings = Rc::clone(&self.settings);
                HostPanel::register(
                    "demo-center",
                    "主内容",
                    &this,
                    move |bridge, window, cx| host_center(bridge, &settings, window, cx),
                    &portal,
                    cx,
                );
                let logs = Rc::clone(&self.logs);
                let page = cx.new(|cx| {
                    HostPanel::new(
                        "demo-logs",
                        "插件日志",
                        &this,
                        move |bridge, window, cx| host_logs(bridge, &logs, window, cx),
                        cx,
                    )
                });
                portal.set_dock(
                    DockPlacement::Bottom,
                    PortalDock::new(PortalLayout::tabs().panel(page)).size(180.0),
                    window,
                    cx,
                );
                let logs = Rc::clone(&self.logs);
                HostPanel::register(
                    "demo-logs",
                    "插件日志",
                    &this,
                    move |bridge, window, cx| host_logs(bridge, &logs, window, cx),
                    &portal,
                    cx,
                );
                panels.register(&portal, cx);
                portal
            })
            .clone();
        // 每帧对账：新登记的面板按 zone 放进停靠区（底下的并进插件日志那条），撤掉的拿掉
        panels.sync(&self.bridge, &portal, window, cx);

        let mut root = div()
            .id("root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x141414))
            .text_color(rgb(THEME.text))
            .on_action(cx.listener(|this, _: &ReloadAll, _window, cx| {
                this.reload_all();
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &CloseModal, _window, cx| {
                this.close_modal(None);
                cx.notify();
            }))
            .on_action(cx.listener(
                |this, action: &pluginkit_gpui::PluginMenuAction, _window, cx| {
                    let result =
                        this.bridge
                            .host
                            .call_plugin_fn(&action.plugin_id, &action.fn_name, &[]);
                    if let Err(e) = result {
                        this.activity.push(format!(
                            "✗ 插件菜单 {}::{} 失败: {e}",
                            action.plugin_id, action.fn_name
                        ));
                    }
                    cx.notify();
                },
            ))
            .on_action(|_: &Quit, _window, cx| cx.quit())
            .child(
                div().flex_1().min_h_0().child(
                    h_resizable("splitter")
                        .child(
                            resizable_panel()
                                .size(px(280.0))
                                .size_range(px(180.0)..px(460.0))
                                .fixed()
                                .child(
                                    div()
                                        .id("sidebar-scroll")
                                        .h_full()
                                        .overflow_y_scroll()
                                        .bg(rgb(0x1B1B1B))
                                        .border_r_1()
                                        .border_color(hairline())
                                        .child(self.render_sidebar(cx)),
                                ),
                        )
                        .child(resizable_panel().child(portal.view())),
                ),
            );

        // modal 栈：backdrop + 居中面板（描述树渲染，`__close`/esc/backdrop 关闭）
        // 栈由内建事件泵持有（bridge.open_modals）
        let modal_ids: Vec<String> = self.bridge.open_modals().to_vec();
        for modal_id in modal_ids {
            let Some(entry) = self.bridge.modal_of(&modal_id) else {
                continue;
            };
            let content = match self.bridge.render_modal(&entry, window, cx) {
                Ok(el) => el,
                Err(err) => div()
                    .text_size(px(13.0))
                    .text_color(rgb(THEME.danger))
                    .child(format!("⚠ modal 内容出错: {err}"))
                    .into_any_element(),
            };
            let title = entry.title.clone();
            let id_for_close = modal_id.clone();
            let panel = div()
                .w(px(460.0))
                .max_h(px(540.0))
                .flex()
                .flex_col()
                .gap(px(10.0))
                .bg(rgb(0x1F1F1F))
                .border_1()
                .border_color(hairline())
                .rounded(px(10.0))
                .p_4()
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation(); // 点面板内部不触发 backdrop 关闭
                })
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(15.0))
                                .font_weight(gpui_kit::FontWeight::SEMIBOLD)
                                .child(title),
                        )
                        .child(
                            Button::new(SharedString::from(format!("modal-close-{modal_id}")))
                                .label("关闭")
                                .compact()
                                .on_click(cx.listener(
                                    move |this, _: &gpui_kit::ClickEvent, _w, cx| {
                                        this.close_modal(Some(id_for_close.clone()));
                                        cx.notify();
                                    },
                                )),
                        ),
                )
                .child(div().h(px(1.0)).w_full().bg(hairline()))
                .child(content);
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgba(0x000000B0))
                    .occlude()
                    .on_mouse_down(MouseButton::Left, {
                        let id = modal_id.clone();
                        cx.listener(move |this, _: &gpui_kit::MouseDownEvent, _w, cx| {
                            this.close_modal(Some(id.clone()));
                            cx.notify();
                        })
                    })
                    .child(panel),
            );
        }
        root
    }
}

fn main() {
    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(|cx: &mut App| {
            gpui_kit::init(cx);
            ComponentTheme::change(ThemeMode::Dark, None, cx);

            cx.bind_keys([
                KeyBinding::new("cmd-r", ReloadAll, None),
                KeyBinding::new("escape", CloseModal, None),
            ]);

            let options = gpui_kit::WindowOptions {
                window_bounds: Some(gpui_kit::WindowBounds::Windowed(gpui_kit::Bounds {
                    origin: gpui_kit::point(px(80.0), px(80.0)),
                    size: gpui_kit::size(px(1000.0), px(680.0)),
                })),
                window_min_size: Some(gpui_kit::size(px(720.0), px(480.0))),
                titlebar: Some(gpui_kit::TitlebarOptions {
                    title: Some("pluginkit demo".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(gpui_kit::point(px(8.0), px(8.0))),
                }),
                ..Default::default()
            };

            cx.open_window(options, |window, cx| {
                let view = cx.new(|cx| AppView::new(window, cx));
                cx.new(|cx| gpui_kit::component::Root::new(view, window, cx))
            })
            .expect("打开窗口失败");

            cx.activate(true);
        });
}
