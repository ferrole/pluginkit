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

/// 宿主自定义扩展点种类的声明：宿主经
/// `PluginHost::register_extension_kind_with` 登记，或写在宿主描述文件的
/// `[[extension_kinds]]` 里。
#[derive(Debug, Clone, PartialEq)]
pub struct ExtensionKind {
    /// 种类名：脚本 `register_extension(kind, …)` 的第一个参数。
    pub name: String,
    /// 登记它所需的权限，全部要有。
    pub permissions: Vec<String>,
    /// `opts` 的 schema：JSON Schema 的一个子集（见 [`crate::schema`]）。
    /// None 不校验。
    pub opts_schema: Option<serde_json::Value>,
    /// 一句话说明：这个种类的登记宿主怎么用、什么时候回调。
    pub description: String,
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

    /// 登记用的全局唯一 id。`owner` 返回某 id 当前的归属插件：
    /// - 没被占用：沿用原 id；
    /// - 被别的插件占用：改成 `<id>@<插件 id>`（仍被占用就追加 `#2`、`#3`…），
    ///   登记照样成功——独立作者的插件撞名不该导致装不上；
    /// - 被自己占用：返回 None，同一插件重复登记同一个 id 是脚本错误。
    fn qualified_id(
        owner: impl Fn(&str) -> Option<String>,
        id: &str,
        plugin_id: &str,
    ) -> Option<(String, bool)> {
        match owner(id) {
            None => Some((id.to_string(), false)),
            Some(owner) if owner == plugin_id => None,
            Some(_) => {
                let base = format!("{id}@{plugin_id}");
                let mut candidate = base.clone();
                let mut n = 1;
                while owner(&candidate).is_some() {
                    n += 1;
                    candidate = format!("{base}#{n}");
                }
                Some((candidate, true))
            }
        }
    }

    /// 登记命令，返回最终采用的命令名及是否因撞名改过（见
    /// [`Self::qualified_id`]）。自己重复登记返回 Err。
    pub fn add_command(&mut self, mut entry: CommandEntry) -> Result<(String, bool), String> {
        let (name, renamed) = Self::qualified_id(
            |n| self.commands.get(n).map(|e| e.plugin_id.clone()),
            &entry.name,
            &entry.plugin_id,
        )
        .ok_or_else(|| format!("命令名 {:?} 已被注册", entry.name))?;
        entry.name = name.clone();
        self.commands.insert(name.clone(), entry);
        Ok((name, renamed))
    }

    pub fn command(&self, name: &str) -> Option<&CommandEntry> {
        self.commands.get(name)
    }

    pub fn add_menu(&mut self, entry: MenuEntry) {
        self.menus.push(entry);
    }

    /// 登记面板，返回最终采用的 id 及是否因撞名改过（见
    /// [`Self::qualified_id`]）。自己重复登记返回 Err。
    pub fn add_panel(&mut self, mut entry: PanelEntry) -> Result<(String, bool), String> {
        let (id, renamed) = Self::qualified_id(
            |i| self.panels.iter().find(|p| p.id == i).map(|p| p.plugin_id.clone()),
            &entry.id,
            &entry.plugin_id,
        )
        .ok_or_else(|| format!("面板 id {:?} 已被注册", entry.id))?;
        entry.id = id.clone();
        self.panels.push(entry);
        Ok((id, renamed))
    }

    /// 登记弹窗，返回最终采用的 id 及是否因撞名改过（见
    /// [`Self::qualified_id`]）。自己重复登记返回 Err。
    pub fn add_modal(&mut self, mut entry: ModalEntry) -> Result<(String, bool), String> {
        let (id, renamed) = Self::qualified_id(
            |i| self.modals.iter().find(|m| m.id == i).map(|m| m.plugin_id.clone()),
            &entry.id,
            &entry.plugin_id,
        )
        .ok_or_else(|| format!("modal id {:?} 已被注册", entry.id))?;
        entry.id = id.clone();
        self.modals.push(entry);
        Ok((id, renamed))
    }

    /// 登记平铺页面，返回最终采用的 id 及是否因撞名改过（见
    /// [`Self::qualified_id`]）。自己重复登记返回 Err。
    pub fn add_page(&mut self, mut entry: PageEntry) -> Result<(String, bool), String> {
        let (id, renamed) = Self::qualified_id(
            |i| self.pages.iter().find(|p| p.id == i).map(|p| p.plugin_id.clone()),
            &entry.id,
            &entry.plugin_id,
        )
        .ok_or_else(|| format!("page id {:?} 已被注册", entry.id))?;
        entry.id = id.clone();
        self.pages.push(entry);
        Ok((id, renamed))
    }

    pub fn page_of(&self, id: &str) -> Option<&PageEntry> {
        self.pages.iter().find(|p| p.id == id)
    }

    pub fn pages(&self) -> &[PageEntry] {
        &self.pages
    }

    /// 登记游戏 chrome 槽位，返回最终采用的 id 及是否因撞名改过（见
    /// [`Self::qualified_id`]）。自己重复登记返回 Err。
    pub fn add_game_chrome(
        &mut self,
        mut entry: GameChromeEntry,
    ) -> Result<(String, bool), String> {
        let (id, renamed) = Self::qualified_id(
            |i| {
                self.game_chromes
                    .iter()
                    .find(|c| c.id == i)
                    .map(|c| c.plugin_id.clone())
            },
            &entry.id,
            &entry.plugin_id,
        )
        .ok_or_else(|| format!("game chrome id {:?} 已被注册", entry.id))?;
        entry.id = id.clone();
        self.game_chromes.push(entry);
        Ok((id, renamed))
    }

    pub fn game_chrome_of(&self, id: &str) -> Option<&GameChromeEntry> {
        self.game_chromes.iter().find(|c| c.id == id)
    }

    pub fn game_chromes(&self) -> &[GameChromeEntry] {
        &self.game_chromes
    }

    /// 登记游戏库列表视图，返回最终采用的 id 及是否因撞名改过（见
    /// [`Self::qualified_id`]）。自己重复登记返回 Err。
    pub fn add_library_view(
        &mut self,
        mut entry: LibraryViewEntry,
    ) -> Result<(String, bool), String> {
        let (id, renamed) = Self::qualified_id(
            |i| {
                self.library_views
                    .iter()
                    .find(|v| v.id == i)
                    .map(|v| v.plugin_id.clone())
            },
            &entry.id,
            &entry.plugin_id,
        )
        .ok_or_else(|| format!("库视图 id {:?} 已被注册", entry.id))?;
        entry.id = id.clone();
        self.library_views.push(entry);
        Ok((id, renamed))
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

    /// 登记一条宿主自定义扩展点，返回最终采用的 id 及是否因撞名改过（见
    /// [`Self::qualified_id`]）。匿名登记（id 为空）可重复，返回空 id。
    /// 带 id 的登记在同一插件内重复返回 Err。
    pub fn add_extension(&mut self, mut entry: ExtensionEntry) -> Result<(String, bool), String> {
        if entry.id.is_empty() {
            self.extensions.push(entry);
            return Ok((String::new(), false));
        }
        let (id, renamed) = Self::qualified_id(
            |i| {
                self.extensions
                    .iter()
                    .find(|e| e.kind == entry.kind && e.id == i)
                    .map(|e| e.plugin_id.clone())
            },
            &entry.id,
            &entry.plugin_id,
        )
        .ok_or_else(|| {
            format!(
                "扩展点 {:?} 的 id {:?} 已被注册",
                entry.kind, entry.id
            )
        })?;
        entry.id = id.clone();
        self.extensions.push(entry);
        Ok((id, renamed))
    }

    /// 某种类的全部登记（按注册顺序）。
    pub fn extensions_of(&self, kind: &str) -> Vec<ExtensionEntry> {
        self.extensions
            .iter()
            .filter(|e| e.kind == kind)
            .cloned()
            .collect()
    }

    /// 摘掉 `items` 里满足条件的全部登记，返回是否摘到过。
    fn drop_matching<T>(items: &mut Vec<T>, pred: impl Fn(&T) -> bool) -> bool {
        let before = items.len();
        items.retain(|item| !pred(item));
        items.len() != before
    }

    /// 撤销登记（脚本 `unregister_*`）。只能摘自己名下的：别的插件的登记
    /// 返回 false。界面和扩展点的 id 用登记时返回的最终 id。菜单、hook
    /// 和上下文菜单按登记时给的内容匹配，同一个插件重复登记过同一条就
    /// 一起摘掉。
    pub fn remove_command(&mut self, plugin_id: &str, name: &str) -> bool {
        self.commands
            .get(name)
            .is_some_and(|e| e.plugin_id == plugin_id)
            && self.commands.remove(name).is_some()
    }

    pub fn remove_menu(
        &mut self,
        plugin_id: &str,
        path: &str,
        fn_name: &str,
        tray: bool,
    ) -> bool {
        Self::drop_matching(&mut self.menus, |m| {
            m.plugin_id == plugin_id && m.path == path && m.fn_name == fn_name && m.tray == tray
        })
    }

    pub fn remove_context_menu(&mut self, plugin_id: &str, label: &str, fn_name: &str) -> bool {
        Self::drop_matching(&mut self.context_menus, |m| {
            m.plugin_id == plugin_id && m.label == label && m.fn_name == fn_name
        })
    }

    pub fn remove_panel(&mut self, plugin_id: &str, id: &str) -> bool {
        Self::drop_matching(&mut self.panels, |p| p.plugin_id == plugin_id && p.id == id)
    }

    pub fn remove_modal(&mut self, plugin_id: &str, id: &str) -> bool {
        Self::drop_matching(&mut self.modals, |m| m.plugin_id == plugin_id && m.id == id)
    }

    pub fn remove_page(&mut self, plugin_id: &str, id: &str) -> bool {
        Self::drop_matching(&mut self.pages, |p| p.plugin_id == plugin_id && p.id == id)
    }

    pub fn remove_game_chrome(&mut self, plugin_id: &str, id: &str) -> bool {
        Self::drop_matching(&mut self.game_chromes, |c| {
            c.plugin_id == plugin_id && c.id == id
        })
    }

    pub fn remove_library_view(&mut self, plugin_id: &str, id: &str) -> bool {
        Self::drop_matching(&mut self.library_views, |v| {
            v.plugin_id == plugin_id && v.id == id
        })
    }

    /// 摘掉 `plugin_id` 对 `event` 用 `fn_name` 的全部订阅，返回摘掉的条数。
    pub fn remove_hooks(&mut self, plugin_id: &str, event: &str, fn_name: &str) -> usize {
        let before = self.hooks.len();
        self.hooks.retain(|h| {
            !(h.plugin_id == plugin_id && h.event == event && h.fn_name == fn_name)
        });
        before - self.hooks.len()
    }

    /// 摘掉 `plugin_id` 在 `kind` 里 id 为 `id` 的登记。匿名登记（id 为空）
    /// 没法按 id 找，用 [`Self::remove_extensions`]。
    pub fn remove_extension(&mut self, plugin_id: &str, kind: &str, id: &str) -> bool {
        if id.is_empty() {
            return false;
        }
        Self::drop_matching(&mut self.extensions, |e| {
            e.plugin_id == plugin_id && e.kind == kind && e.id == id
        })
    }

    /// 摘掉 `plugin_id` 在 `kind` 里的全部登记（带 id 的和匿名的），返回
    /// 摘掉的条数。
    pub fn remove_extensions(&mut self, plugin_id: &str, kind: &str) -> usize {
        let before = self.extensions.len();
        self.extensions
            .retain(|e| !(e.plugin_id == plugin_id && e.kind == kind));
        before - self.extensions.len()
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
        assert!(r
            .add_command(CommandEntry {
                plugin_id: "a".into(),
                name: "go".into(),
                fn_name: "on_go".into(),
            })
            .is_ok());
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

    /// 别的插件撞名：登记照样成功，id 改成 `<id>@<插件 id>`；自己重复
    /// 登记同一个 id 才报错。
    #[test]
    fn id_taken_by_another_plugin_is_qualified() {
        let mut r = Registry::new();
        let e = |p: &str, name: &str| CommandEntry {
            plugin_id: p.into(),
            name: name.into(),
            fn_name: "on_go".into(),
        };
        assert_eq!(r.add_command(e("a", "go")), Ok(("go".into(), false)));
        assert_eq!(r.add_command(e("b", "go")), Ok(("go@b".into(), true)));
        assert!(r.add_command(e("a", "go")).is_err(), "同一插件重复登记");
        assert!(r.add_command(e("b", "go@b")).is_err());
        // 先注册的保持原名，两个都路由到各自的插件
        assert_eq!(r.command("go").unwrap().plugin_id, "a");
        assert_eq!(r.command("go@b").unwrap().plugin_id, "b");
        // `<id>@<插件 id>` 本身也被占：追加序号
        r.add_command(e("c", "go@c")).unwrap();
        assert_eq!(r.add_command(e("c", "go")), Ok(("go@c#2".into(), true)));
    }

    #[test]
    fn same_id_in_different_kinds_does_not_conflict() {
        let mut r = Registry::new();
        r.add_command(CommandEntry {
            plugin_id: "a".into(),
            name: "tools".into(),
            fn_name: "f".into(),
        })
        .unwrap();
        let panel = r
            .add_panel(PanelEntry {
                plugin_id: "b".into(),
                id: "tools".into(),
                render_fn: "f".into(),
                default_zone: "right".into(),
            })
            .unwrap();
        assert_eq!(panel, ("tools".into(), false));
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
        assert!(r.add_game_chrome(e("a", None)).is_ok());
        // 另一插件的同名槽位改用 `shell@b`，两个都在
        assert_eq!(
            r.add_game_chrome(e("b", Some("chrome_prefs"))).unwrap(),
            ("shell@b".into(), true)
        );
        assert_eq!(
            r.game_chrome_of("shell").map(|c| c.plugin_id.as_str()),
            Some("a")
        );
        assert_eq!(r.game_chrome_of("shell@b").map(|c| c.plugin_id.as_str()), Some("b"));

        r.remove_plugin("a");
        assert!(!r.is_empty());
        assert!(r.game_chrome_of("shell").is_none());
        // 摘除后原名空出，可重新注册
        assert!(r.add_game_chrome(e("c", Some("chrome_prefs"))).is_ok());
        assert!(r.game_chrome_of("shell").is_some());
        r.remove_plugin("b");
        assert_eq!(r.game_chromes().len(), 1);
        r.remove_plugin("c");
        assert!(r.is_empty());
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
        assert!(r.add_library_view(e("a")).is_ok());
        assert_eq!(
            r.add_library_view(e("b")).unwrap(),
            ("arcade@b".into(), true)
        );
        assert_eq!(
            r.library_view_of("arcade").map(|v| v.plugin_id.as_str()),
            Some("a")
        );
        assert_eq!(
            r.library_view_of("arcade@b").map(|v| v.plugin_id.as_str()),
            Some("b")
        );
        assert_eq!(r.library_views().len(), 2);

        r.remove_plugin("a");
        assert!(r.library_view_of("arcade").is_none());
        assert!(r.library_view_of("arcade@b").is_some());
        r.remove_plugin("b");
        assert!(r.is_empty());
        assert!(r.add_library_view(e("b")).is_ok());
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
        assert!(r.add_extension(e("route", "a", "")).is_ok());
        assert!(r.add_extension(e("route", "a", "")).is_ok()); // 匿名可重复
        assert!(r.add_extension(e("route", "a", "games")).is_ok());
        // 另一插件的同名 id 在种类内改名，不冲突
        assert_eq!(
            r.add_extension(e("route", "b", "games")).unwrap(),
            ("games@b".into(), true)
        );
        // 同一插件重复登记同一个 id 才报错
        assert!(r.add_extension(e("route", "a", "games")).is_err());
        assert!(r.add_extension(e("cron", "b", "games")).is_ok()); // 跨种类不冲突
        assert_eq!(r.extensions_of("route").len(), 4);

        r.remove_plugin("a");
        assert_eq!(r.extensions_of("route").len(), 1);
        assert_eq!(r.extensions_of("route")[0].plugin_id, "b");
        r.remove_plugin("b");
        assert!(r.is_empty());
    }
}
