//! 菜单/tray 桥：插件声明的 menu/tray 条目 → gpui 原生菜单与 tray-icon 菜单。
//!
//! 插件注册的 `path` 是 `分组/子组/条目`（`/` 分隔）；本模块负责
//! 路径拆分 → 嵌套 submenu 树 + 参数化 Action。

use gpui_kit::{Action, Menu, MenuItem, SharedString};
use pluginkit::PluginHost;

/// 参数化动作：携带来源插件与要调的函数名。
/// 宿主在根元素 `.on_action` 里分发（call_plugin_fn + notify）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginMenuAction {
    pub plugin_id: String,
    pub fn_name: String,
}

impl Action for PluginMenuAction {
    fn boxed_clone(&self) -> Box<dyn Action> {
        Box::new(self.clone())
    }

    fn partial_eq(&self, other: &dyn Action) -> bool {
        (other as &dyn std::any::Any)
            .downcast_ref::<Self>()
            .is_some_and(|other| other == self)
    }

    fn name(&self) -> &'static str {
        "PluginMenuAction"
    }

    fn name_for_type() -> &'static str
    where
        Self: Sized,
    {
        "PluginMenuAction"
    }

    /// 菜单动作只经菜单点击分发，不从 keymap JSON 构建。
    fn build(_: serde_json::Value) -> gpui_kit::Result<Box<dyn Action>> {
        anyhow::bail!("PluginMenuAction 携带插件路由信息，无法从 JSON 构建")
    }
}

/// 收集插件菜单条目（不含 tray）：path → action。
pub fn menu_items(host: &PluginHost) -> Vec<(String, PluginMenuAction)> {
    collect(host, false)
}

/// 菜单键位表的表内查重（roadmap §4.6，纯函数）。输入 (path, keystroke)
/// 请求列表，同 keystroke（大小写不敏感）配给多条 path 时**先到先得**：
/// 排序保证判定与 HashMap 遍历顺序无关，重复者剔除并回传 path 供上层
/// log_warn。与宿主 keymap 的冲突不在这里查——那需要 App（见
/// [`crate::bridge::UiBridge::bind_menu_keys`]）。
pub(crate) fn dedupe_menu_keys(
    wanted: Vec<(String, String)>,
) -> (Vec<(String, String)>, Vec<String>) {
    // 按 path 排序：同键冲突时「谁赢」必须确定（HashMap 遍历序不稳定）
    let mut wanted = wanted;
    wanted.sort_by(|a, b| a.0.cmp(&b.0));
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut dups = Vec::new();
    let mut ok = Vec::with_capacity(wanted.len());
    for (path, key) in wanted {
        let norm = key.to_lowercase();
        if !seen.insert(norm) {
            dups.push(path);
            continue;
        }
        ok.push((path, key));
    }
    (ok, dups)
}

/// 收集插件 tray 条目：path → action（宿主拿去构建 tray-icon 菜单）。
pub fn tray_items(host: &PluginHost) -> Vec<(String, PluginMenuAction)> {
    collect(host, true)
}

fn collect(host: &PluginHost, tray: bool) -> Vec<(String, PluginMenuAction)> {
    host.menus(tray)
        .into_iter()
        .map(|m| {
            (
                m.path,
                PluginMenuAction {
                    plugin_id: m.plugin_id,
                    fn_name: m.fn_name,
                },
            )
        })
        .collect()
}

/// 把扁平的 `分组/子组/条目` 列表构建为一棵原生菜单（嵌套 submenu）。
/// `base_name` 是顶层菜单名（如 "插件"）。
pub fn build_menu_tree(base_name: &str, items: Vec<(String, PluginMenuAction)>) -> Vec<Menu> {
    if items.is_empty() {
        return vec![];
    }
    // 按 path 前缀分组构建子树；叶段挂 action。
    let mut root = MenuNode::Group(Vec::new());
    for (path, action) in items {
        let segs: Vec<&str> = path.split('/').collect();
        insert_path(&mut root, &segs, action);
    }
    let node = match root {
        MenuNode::Group(children) => Menu {
            name: SharedString::from(base_name),
            items: render_children(&children),
            disabled: false,
        },
        MenuNode::Leaf(_) => unreachable!("根节点必为 Group"),
    };
    vec![node]
}

enum MenuNode {
    Group(Vec<(String, MenuNode)>),
    Leaf(PluginMenuAction),
}

fn insert_path(node: &mut MenuNode, segs: &[&str], action: PluginMenuAction) {
    let MenuNode::Group(children) = node else {
        return;
    };
    if segs.len() == 1 {
        // 叶子；同名冲突不覆盖，直接追加（注册表不强制唯一）
        children.push((segs[0].to_string(), MenuNode::Leaf(action)));
        return;
    }
    // 找已存在的同名分组复用，否则新建
    let existing = children
        .iter_mut()
        .find(|(n, c)| n == segs[0] && matches!(c, MenuNode::Group(_)))
        .map(|(_, c)| c);
    let child = match existing {
        Some(c) => c,
        None => {
            children.push((segs[0].to_string(), MenuNode::Group(Vec::new())));
            children.last_mut().map(|(_, c)| c).unwrap()
        }
    };
    insert_path(child, &segs[1..], action);
}

fn render_children(children: &[(String, MenuNode)]) -> Vec<MenuItem> {
    children
        .iter()
        .map(|(name, node)| match node {
            MenuNode::Leaf(action) => MenuItem::action(name.clone(), action.clone()),
            MenuNode::Group(grand) => MenuItem::submenu(Menu {
                name: SharedString::from(name.clone()),
                items: render_children(grand),
                disabled: false,
            }),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn menu_tree_nests_by_path() {
        let mk = |p: &str| PluginMenuAction {
            plugin_id: "p".into(),
            fn_name: p.into(),
        };
        let items = vec![
            ("工具/清理".to_string(), mk("clean")),
            ("工具/导出/JSON".to_string(), mk("json")),
            ("关于".to_string(), mk("about")),
        ];
        let menus = build_menu_tree("插件", items);
        assert_eq!(menus.len(), 1);
        assert_eq!(menus[0].name, "插件");
        // 顶层两个子项：工具(submenu) 与 关于(action)
        assert_eq!(menus[0].items.len(), 2);
        // 无法直接透视 MenuItem 变体，结构正确性靠 example E2E 验证
    }

    #[test]
    fn empty_items_no_menu() {
        assert!(build_menu_tree("插件", vec![]).is_empty());
    }

    #[test]
    fn menu_key_table_dedupe_conflicts() {
        // 同 keystroke（大小写不敏感）配多条 path：先到先得（按 path 字节
        // 序排序保证与 HashMap 遍历顺序无关），重复者剔除并回传供 log_warn
        let wanted = vec![
            ("工具/清理".to_string(), "cmd-shift-c".to_string()),
            ("工具/备份".to_string(), "Cmd-Shift-C".to_string()),
            ("关于".to_string(), "cmd-alt-i".to_string()),
        ];
        let (ok, dups) = dedupe_menu_keys(wanted);
        // path 序：关于 < 工具/备份 < 工具/清理（字节序）——「工具/备份」赢
        assert_eq!(
            ok,
            vec![
                ("关于".to_string(), "cmd-alt-i".to_string()),
                ("工具/备份".to_string(), "Cmd-Shift-C".to_string()),
            ]
        );
        assert_eq!(dups, vec!["工具/清理".to_string()]);
        // 无重复：原样通过
        let (ok, dups) = dedupe_menu_keys(vec![
            ("a".to_string(), "cmd-1".to_string()),
            ("b".to_string(), "cmd-2".to_string()),
        ]);
        assert_eq!(ok.len(), 2);
        assert!(dups.is_empty());
        // 空表：空结果
        let (ok, dups) = dedupe_menu_keys(vec![]);
        assert!(ok.is_empty() && dups.is_empty());
    }
}
