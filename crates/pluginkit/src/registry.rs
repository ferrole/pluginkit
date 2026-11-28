//! 扩展点注册表：插件通过宿主函数（`register_*`）声明，宿主据此路由调用。
//!
//! P0 覆盖全部声明类扩展点（commands/menus/tray/panels/modals/hooks），
//! gpui 侧的"消费"在 pluginkit-gpui 落地。

use std::collections::HashMap;

/// 命令项（actions 体系的脚本侧入口）。
#[derive(Debug, Clone)]
pub struct CommandEntry {
    pub plugin_id: String,
    pub name: String,
    pub fn_name: String,
}

/// 菜单/托盘项。`path` 是 `主分组/子分组/条目` 形式。
#[derive(Debug, Clone)]
pub struct MenuEntry {
    pub plugin_id: String,
    pub path: String,
    pub fn_name: String,
    pub tray: bool,
}

/// 面板：脚本渲染函数返回 UI 描述树（协议见 pluginkit-gpui）。
#[derive(Debug, Clone)]
pub struct PanelEntry {
    pub plugin_id: String,
    pub id: String,
    pub render_fn: String,
    pub default_zone: String,
}

/// 弹窗声明（宿主侧走既有 ModalDesc 体系，插件只给数据与回调）。
#[derive(Debug, Clone)]
pub struct ModalEntry {
    pub plugin_id: String,
    pub id: String,
    pub title: String,
    pub open_fn: String,
}

/// 平铺页面（Page）声明：整页视图（非 modal），宿主提供返回按钮，插件
/// 经 open_fn 返回 UI 描述树。与 modal/panel/toast 并列的第四种 UI 载体。
#[derive(Debug, Clone)]
pub struct PageEntry {
    pub plugin_id: String,
    pub id: String,
    pub title: String,
    pub open_fn: String,
}

/// 游戏界面 chrome 槽位声明：宿主在游戏运行页渲染 render_fn 返回的
/// 描述树（ctx 入参 = 运行态快照 `#{platform, name, fullscreen, …}`），
/// 可选 prefs_fn 返回 `#{hide: [id…]}` 声明式隐藏宿主 chrome 元素。
#[derive(Debug, Clone)]
pub struct GameChromeEntry {
    pub plugin_id: String,
    pub id: String,
    /// 宿主传 ctx 调用，返回描述树（画布占位用 `x_game_canvas` 节点）。
    pub render_fn: String,
    /// 可选：返回 `#{ hide: ["status_bar", …] }`；空串/() 视为未提供。
    pub prefs_fn: Option<String>,
}

/// 游戏库列表视图提供者（ui-customization.md §3 / P2）：插件整体接管
/// 库页「游戏列表区」的布局与视觉（如街机厅封面卡片墙）。宿主每次调
/// render_fn 传一页快照（`#{ entries, page_ix, page_count, total,
/// selected, query }`），返回描述树；翻页由宿主拦截树内 `data.__page`
/// 事件驱动。数据源/启动流程/翻页窗口/导航管道归宿主——视图是可选
/// 替换不是劫持，插件出错/卸载一律回落内置列表。
#[derive(Debug, Clone)]
pub struct LibraryViewEntry {
    pub plugin_id: String,
    /// 视图 id（全局唯一；设置页切换与 `__page` 事件路由都按它定位）。
    pub id: String,
    /// 设置页「列表样式」栏目的展示名。
    pub label: String,
    /// 宿主传一页快照调用，返回描述树。
    pub render_fn: String,
    /// 视图自绘平台筛选行（register_library_view 4 参重载
    /// `#{ owns_filter_row: true }` 声明）：宿主内置筛选 chips 行让位，
    /// 平台切换 UI 由快照的 `platforms`/`filter` 字段 +
    /// `host_call("set_library_filter", …)` 承接。不声明时宿主筛选行照常
    /// 渲染（快照里的 platforms/filter 字段只是数据，不强制使用）。
    pub owns_filter_row: bool,
}

/// 上下文菜单条目：宿主在 ROM 右键/卡片菜单里追加，点击时以
/// {path, name} ROM 上下文调用 fn_name。
#[derive(Debug, Clone)]
pub struct ContextMenuEntry {
    pub plugin_id: String,
    pub label: String,
    pub fn_name: String,
}

/// 生命周期钩子：宿主在事件发生时按注册顺序回调。
#[derive(Debug, Clone)]
pub struct HookEntry {
    pub plugin_id: String,
    pub event: String,
    pub fn_name: String,
}

/// 宿主自定义扩展点的一条登记（脚本 `register_extension(kind, …)`）。
/// 种类由宿主经 `PluginHost::register_extension_kind` 登记；怎么解释
/// `opts`、何时回调 `fn_name` 都由宿主定——core 只管登记、去重与随插件卸载。
#[derive(Debug, Clone)]
pub struct ExtensionEntry {
    pub kind: String,
    pub plugin_id: String,
    /// 种类内全局唯一的标识；匿名登记为空串。
    pub id: String,
    pub fn_name: String,
    /// 登记时附带的选项（object map；没给为空 map）。
    pub opts: serde_json::Value,
}

#[derive(Debug, Default, Clone)]
pub struct Registry {
    commands: HashMap<String, CommandEntry>, // name -> entry（命令名全局唯一）
    menus: Vec<MenuEntry>,
    panels: Vec<PanelEntry>,
    modals: Vec<ModalEntry>,
    pages: Vec<PageEntry>,
    game_chromes: Vec<GameChromeEntry>,
    library_views: Vec<LibraryViewEntry>,
    hooks: Vec<HookEntry>,
    context_menus: Vec<ContextMenuEntry>,
    /// 宿主自定义扩展点登记（`register_extension`），按注册顺序。
    extensions: Vec<ExtensionEntry>,
}

impl Registry {
    pub fn new() -> Self {
        Self::default()
    }

    /// 注册命令；命令名冲突返回 false（脚本侧收到错误）。
    pub fn add_command(&mut self, entry: CommandEntry) -> bool {
        if self.commands.contains_key(&entry.name) {
            return false;
        }
        self.commands.insert(entry.name.clone(), entry);
        true
    }

    pub fn command(&self, name: &str) -> Option<&CommandEntry> {
        self.commands.get(name)
    }

    pub fn add_menu(&mut self, entry: MenuEntry) {
        self.menus.push(entry);
    }

    /// 注册面板；panel id 全局唯一（描述树事件的 panel 字段按 id 路由，
    /// 重名会导致事件双路由），冲突返回 false。
    pub fn add_panel(&mut self, entry: PanelEntry) -> bool {
        if self.panels.iter().any(|p| p.id == entry.id) {
            return false;
        }
        self.panels.push(entry);
        true
    }

    /// 注册弹窗；modal id 全局唯一，冲突返回 false。
    pub fn add_modal(&mut self, entry: ModalEntry) -> bool {
        if self.modals.iter().any(|m| m.id == entry.id) {
            return false;
        }
        self.modals.push(entry);
        true
    }

    /// 注册平铺页面；page id 全局唯一（同 modal：事件按 id 路由），冲突
    /// 返回 false。
    pub fn add_page(&mut self, entry: PageEntry) -> bool {
        if self.pages.iter().any(|p| p.id == entry.id) {
            return false;
        }
        self.pages.push(entry);
        true
    }

    pub fn page_of(&self, id: &str) -> Option<&PageEntry> {
        self.pages.iter().find(|p| p.id == id)
    }

    pub fn pages(&self) -> &[PageEntry] {
        &self.pages
    }

    /// 注册游戏 chrome 槽位；id 全局唯一（多插件抢同一槽位会造成 chrome
    /// 双渲染），冲突返回 false。
    pub fn add_game_chrome(&mut self, entry: GameChromeEntry) -> bool {
        if self.game_chromes.iter().any(|c| c.id == entry.id) {
            return false;
        }
        self.game_chromes.push(entry);
        true
    }

    pub fn game_chrome_of(&self, id: &str) -> Option<&GameChromeEntry> {
        self.game_chromes.iter().find(|c| c.id == id)
    }

    pub fn game_chromes(&self) -> &[GameChromeEntry] {
        &self.game_chromes
    }

    /// 注册游戏库列表视图；id 全局唯一（设置页切换与 `__page` 事件路由
    /// 都按 id 定位），冲突返回 false。
    pub fn add_library_view(&mut self, entry: LibraryViewEntry) -> bool {
        if self.library_views.iter().any(|v| v.id == entry.id) {
            return false;
        }
        self.library_views.push(entry);
        true
    }

    pub fn library_view_of(&self, id: &str) -> Option<&LibraryViewEntry> {
        self.library_views.iter().find(|v| v.id == id)
    }

    pub fn library_views(&self) -> &[LibraryViewEntry] {
        &self.library_views
    }

    pub fn add_hook(&mut self, entry: HookEntry) {
        self.hooks.push(entry);
    }

    /// 注册上下文菜单条目（ROM 右键/卡片菜单）。
    pub fn add_context_menu(&mut self, entry: ContextMenuEntry) {
        self.context_menus.push(entry);
    }

    pub fn context_menus(&self) -> &[ContextMenuEntry] {
        &self.context_menus
    }

    pub fn hooks_for(&self, event: &str) -> Vec<&HookEntry> {
        self.hooks.iter().filter(|h| h.event == event).collect()
    }

    /// 登记一条宿主自定义扩展点。带 id 的登记在种类内全局唯一，冲突
    /// 返回 false（脚本侧收到错误）；匿名登记可重复。
    pub fn add_extension(&mut self, entry: ExtensionEntry) -> bool {
        let taken = !entry.id.is_empty()
            && self
                .extensions
                .iter()
                .any(|e| e.kind == entry.kind && e.id == entry.id);
        if taken {
            return false;
        }
        self.extensions.push(entry);
        true
    }

    /// 某种类的全部登记（按注册顺序）。
    pub fn extensions_of(&self, kind: &str) -> Vec<ExtensionEntry> {
        self.extensions
            .iter()
            .filter(|e| e.kind == kind)
            .cloned()
            .collect()
    }

    pub fn menus(&self) -> &[MenuEntry] {
        &self.menus
    }

    pub fn panels(&self) -> &[PanelEntry] {
        &self.panels
    }

    pub fn modals(&self) -> &[ModalEntry] {
        &self.modals
    }

    pub fn commands(&self) -> impl Iterator<Item = &CommandEntry> {
        self.commands.values()
    }

    pub fn hooks(&self) -> &[HookEntry] {
        &self.hooks
    }

    /// 卸载/禁用插件时摘除其全部注册项。
    pub fn remove_plugin(&mut self, plugin_id: &str) {
        self.commands.retain(|_, e| e.plugin_id != plugin_id);
        self.menus.retain(|e| e.plugin_id != plugin_id);
        self.panels.retain(|e| e.plugin_id != plugin_id);
        self.modals.retain(|e| e.plugin_id != plugin_id);
        self.pages.retain(|e| e.plugin_id != plugin_id);
        self.game_chromes.retain(|e| e.plugin_id != plugin_id);
        self.library_views.retain(|e| e.plugin_id != plugin_id);
        self.hooks.retain(|e| e.plugin_id != plugin_id);
        self.context_menus.retain(|e| e.plugin_id != plugin_id);
        self.extensions.retain(|e| e.plugin_id != plugin_id);
    }

    pub fn is_empty(&self) -> bool {
        self.commands.is_empty()
            && self.menus.is_empty()
            && self.panels.is_empty()
            && self.modals.is_empty()
            && self.pages.is_empty()
            && self.game_chromes.is_empty()
            && self.library_views.is_empty()
            && self.hooks.is_empty()
            && self.context_menus.is_empty()
            && self.extensions.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_plugin_clears_all() {
        let mut r = Registry::new();
        assert!(r.add_command(CommandEntry {
            plugin_id: "a".into(),
            name: "go".into(),
            fn_name: "on_go".into(),
        }));
        r.add_menu(MenuEntry {
            plugin_id: "a".into(),
            path: "工具/清理".into(),
            fn_name: "on_clean".into(),
            tray: false,
        });
        r.add_hook(HookEntry {
            plugin_id: "a".into(),
            event: "startup".into(),
            fn_name: "on_start".into(),
        });
        assert!(!r.is_empty());

        r.remove_plugin("a");
        assert!(r.is_empty());
        assert!(r.command("go").is_none());
    }

    #[test]
    fn duplicate_command_rejected() {
        let mut r = Registry::new();
        let e = |p: &str| CommandEntry {
            plugin_id: p.into(),
            name: "go".into(),
            fn_name: "on_go".into(),
        };
        assert!(r.add_command(e("a")));
        assert!(!r.add_command(e("b"))); // 命令名全局唯一
    }

    #[test]
    fn game_chrome_conflict_and_unload() {
        let mut r = Registry::new();
        let e = |p: &str, prefs: Option<&str>| GameChromeEntry {
            plugin_id: p.into(),
            id: "shell".into(),
            render_fn: "render_shell".into(),
            prefs_fn: prefs.map(str::to_string),
        };
        assert!(r.add_game_chrome(e("a", None)));
        // id 全局唯一：另一插件抢同名槽位被拒
        assert!(!r.add_game_chrome(e("b", Some("chrome_prefs"))));
        assert_eq!(
            r.game_chrome_of("shell").map(|c| c.plugin_id.as_str()),
            Some("a")
        );

        r.remove_plugin("a");
        assert!(r.is_empty());
        assert!(r.game_chrome_of("shell").is_none());
        // 摘除后槽位空出，可重新注册
        assert!(r.add_game_chrome(e("b", Some("chrome_prefs"))));
    }

    /// 库视图 id 全局唯一（P2）：另一插件抢同名 id 被拒；卸载/禁用摘除
    /// 后设置页切换与 `__page` 路由自然失效（宿主回落内置列表）。
    #[test]
    fn library_view_conflict_and_unload() {
        let mut r = Registry::new();
        let e = |p: &str| LibraryViewEntry {
            plugin_id: p.into(),
            id: "arcade".into(),
            label: "街机厅".into(),
            render_fn: "render_library".into(),
            owns_filter_row: false,
        };
        assert!(r.add_library_view(e("a")));
        assert!(!r.add_library_view(e("b")));
        assert_eq!(
            r.library_view_of("arcade").map(|v| v.plugin_id.as_str()),
            Some("a")
        );
        assert_eq!(r.library_views().len(), 1);

        r.remove_plugin("a");
        assert!(r.library_view_of("arcade").is_none());
        assert!(r.is_empty());
        assert!(r.add_library_view(e("b")));
    }

    /// 宿主自定义扩展点：匿名登记可重复；带 id 的在种类内全局唯一；
    /// 随插件卸载摘除。
    #[test]
    fn extension_id_unique_per_kind_and_cleared_on_unload() {
        let mut r = Registry::new();
        let e = |kind: &str, p: &str, id: &str| ExtensionEntry {
            kind: kind.into(),
            plugin_id: p.into(),
            id: id.into(),
            fn_name: "f".into(),
            opts: serde_json::json!({}),
        };
        assert!(r.add_extension(e("route", "a", "")));
        assert!(r.add_extension(e("route", "a", ""))); // 匿名可重复
        assert!(r.add_extension(e("route", "a", "games")));
        assert!(!r.add_extension(e("route", "b", "games"))); // 种类内 id 全局唯一
        assert!(r.add_extension(e("cron", "b", "games"))); // 跨种类不冲突
        assert_eq!(r.extensions_of("route").len(), 3);
        assert_eq!(r.extensions_of("cron").len(), 1);
        assert!(r.extensions_of("nope").is_empty());

        r.remove_plugin("a");
        assert!(r.extensions_of("route").is_empty());
        assert_eq!(r.extensions_of("cron")[0].plugin_id, "b");
        r.remove_plugin("b");
        assert!(r.is_empty());
    }
}
