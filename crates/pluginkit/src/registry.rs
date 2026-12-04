//! 扩展点注册表：插件通过宿主函数（`register_*`）声明，宿主据此路由调用。
//!
//! 覆盖任何宿主都用得上的声明类扩展点（commands/menus/tray/panels/
//! modals/pages/hooks/上下文菜单）；某个宿主专属的扩展点走宿主自定义的
//! [`ExtensionEntry`]（`PluginHost::register_extension_kind`），不在这里加字段。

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

/// 上下文菜单条目：宿主在右键菜单、卡片菜单里追加，点击时以宿主
/// 自己定义的上下文对象调用 fn_name（如 {path, name}）。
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
            |i| {
                self.panels
                    .iter()
                    .find(|p| p.id == i)
                    .map(|p| p.plugin_id.clone())
            },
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
            |i| {
                self.modals
                    .iter()
                    .find(|m| m.id == i)
                    .map(|m| m.plugin_id.clone())
            },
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
            |i| {
                self.pages
                    .iter()
                    .find(|p| p.id == i)
                    .map(|p| p.plugin_id.clone())
            },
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
        .ok_or_else(|| format!("扩展点 {:?} 的 id {:?} 已被注册", entry.kind, entry.id))?;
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

    pub fn remove_menu(&mut self, plugin_id: &str, path: &str, fn_name: &str, tray: bool) -> bool {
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

    /// 摘掉 `plugin_id` 对 `event` 用 `fn_name` 的全部订阅，返回摘掉的条数。
    pub fn remove_hooks(&mut self, plugin_id: &str, event: &str, fn_name: &str) -> usize {
        let before = self.hooks.len();
        self.hooks
            .retain(|h| !(h.plugin_id == plugin_id && h.event == event && h.fn_name == fn_name));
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
        assert!(
            r.add_command(CommandEntry {
                plugin_id: "a".into(),
                name: "go".into(),
                fn_name: "on_go".into(),
            })
            .is_ok()
        );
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
