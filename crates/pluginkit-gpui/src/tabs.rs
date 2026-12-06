//! 扩展点的贡献一条一页：宿主界面里放一个页签组，插件用
//! `register_extension(kind, …)` 登记的每条贡献各占一页。
//!
//! ```no_run
//! use gpui_kit::{AppContext as _, Context, Entity, IntoElement, ParentElement as _, Render, Styled as _, Window, div};
//! use pluginkit_gpui::HostView;
//! use pluginkit_gpui::tabs::ExtensionTabs;
//! use pluginkit_gpui::render::UiEventTarget;
//!
//! struct Settings {
//!     bridge: pluginkit_gpui::UiBridge,
//!     sections: Entity<ExtensionTabs<Settings>>,
//! }
//!
//! impl UiEventTarget for Settings {
//!     fn on_ui_event(&mut self, ev: pluginkit_gpui::UiEvent, cx: &mut Context<Self>) {
//!         self.bridge.dispatch_standard(ev, cx);
//!     }
//! }
//!
//! impl HostView for Settings {
//!     fn bridge(&self) -> &pluginkit_gpui::UiBridge {
//!         &self.bridge
//!     }
//!     fn bridge_mut(&mut self) -> &mut pluginkit_gpui::UiBridge {
//!         &mut self.bridge
//!     }
//! }
//!
//! impl Render for Settings {
//!     fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
//!         // 放进高度受限的容器，页里的内容才会滚动
//!         div().size_full().flex().flex_col().child(self.sections.clone())
//!     }
//! }
//!
//! // 建页签组：种类、portal 的调色板、宿主视图
//! fn sections(cx: &mut Context<Settings>) -> Entity<ExtensionTabs<Settings>> {
//!     let palette = pluginkit_gpui::portal_palette(&cx.entity().read(cx).bridge().theme());
//!     let this = cx.entity();
//!     cx.new(|cx| ExtensionTabs::new("settings_section", palette, &this, cx))
//! }
//! ```
//!
//! 要点：
//!
//! - 页签的标题：登记时 `opts` 里的 `label`，没有就是登记 id，匿名登记是插件名。
//! - 只有当前页画在屏幕上，也只有当前页的可聚焦控件在导航表里。
//! - 选中的是哪一页按贡献记：插件卸载之后别的页不会被选错。
//! - 宿主视图重绘时它跟着重绘，登记变了（插件装卸）页签跟着变。

use std::rc::Rc;

use anycms_gpui::{Palette, TabItem, TabSet, TabVariant};
use gpui_kit::{
    App, AppContext as _, Context, ElementId, Entity, IntoElement, ParentElement as _, Render,
    SharedString, Styled as _, WeakEntity, Window, div,
};
use pluginkit::ExtensionEntry;

use crate::bridge::UiBridge;
use crate::render::HostView;
use crate::surface::Surface;

/// 这条贡献的界面名，也是它控件事件的 `panel`：`<种类>/<插件 id>/<登记 id>`。
/// 插件 id 排在最前，插件卸载时桥按前缀清掉它的导航条目。
fn key_of(kind: &str, entry: &ExtensionEntry, ix: usize) -> String {
    let id = if entry.id.is_empty() {
        format!("#{ix}")
    } else {
        entry.id.clone()
    };
    format!("{}\0{kind}/{id}", entry.plugin_id)
}

fn label_of(bridge: &UiBridge, entry: &ExtensionEntry, ix: usize) -> SharedString {
    if let Some(label) = entry.opts["label"].as_str().filter(|s| !s.is_empty()) {
        return label.to_owned().into();
    }
    if !entry.id.is_empty() {
        return entry.id.clone().into();
    }
    let name = bridge
        .host
        .manifest_of(&entry.plugin_id)
        .map(|m| m.name.clone())
        .unwrap_or_else(|| entry.plugin_id.clone());
    format!("{name} #{ix}").into()
}

/// 一个扩展点的页签组：每条贡献一页。
pub struct ExtensionTabs<H: HostView> {
    kind: String,
    palette: Palette,
    variant: TabVariant,
    host: WeakEntity<H>,
    /// 最近一帧各页的界面名，按页签的顺序。
    keys: Vec<String>,
    /// 每条贡献的那一页。
    pages: Vec<(String, Entity<Surface<H>>)>,
    /// 当前页是哪条贡献。
    selected: Option<String>,
}

impl<H: HostView> ExtensionTabs<H> {
    pub fn new(
        kind: impl Into<String>,
        palette: Palette,
        host: &Entity<H>,
        cx: &mut Context<Self>,
    ) -> Self {
        crate::surface::follow(cx, host);
        Self {
            kind: kind.into(),
            palette,
            variant: TabVariant::default(),
            host: host.downgrade(),
            keys: Vec::new(),
            pages: Vec::new(),
            selected: None,
        }
    }

    /// 页签行的样子，默认是 [`TabVariant::Underline`]。
    pub fn style(mut self, variant: TabVariant) -> Self {
        self.variant = variant;
        self
    }

    /// 选到第几页（按登记顺序数）。按上一帧的页签认，所以不用读宿主视图，
    /// 宿主在自己的更新里调也不会重复租用；还没画过时不做事。
    pub fn select(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(key) = self.keys.get(ix).cloned() else {
            return;
        };
        self.select_key(key, cx);
    }

    /// 这个种类现在的贡献，连同各自的界面名。
    fn entries(&self, cx: &App) -> Vec<(String, ExtensionEntry)> {
        let Some(host) = self.host.upgrade() else {
            return Vec::new();
        };
        host.read(cx)
            .bridge()
            .host
            .extensions_of(&self.kind)
            .into_iter()
            .enumerate()
            .map(|(ix, entry)| (key_of(&self.kind, &entry, ix), entry))
            .collect()
    }

    fn select_key(&mut self, key: String, cx: &mut Context<Self>) {
        if self.selected.as_ref() == Some(&key) {
            return;
        }
        // 切走的那一页不再画，它登记的条目要摘掉
        if let Some(old) = &self.selected
            && let Some((_, page)) = self.pages.iter().find(|(k, _)| k == old)
        {
            page.clone().update(cx, |page, cx| page.hide_nav(cx));
        }
        self.selected = Some(key);
        cx.notify();
    }
}

impl<H: HostView> Render for ExtensionTabs<H> {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(host) = self.host.upgrade() else {
            return div().into_any_element();
        };
        let entries = self.entries(cx);
        if entries.is_empty() {
            return div().into_any_element();
        }
        self.keys = entries.iter().map(|(key, _)| key.clone()).collect();
        let labels: Vec<SharedString> = entries
            .iter()
            .enumerate()
            .map(|(ix, (_, entry))| label_of(host.read(cx).bridge(), entry, ix))
            .collect();
        let mut pages = Vec::with_capacity(entries.len());
        for (key, entry) in &entries {
            let page = match self.pages.iter().find(|(k, _)| k == key) {
                Some((_, page)) => page.clone(),
                None => {
                    let (kind, entry) = (self.kind.clone(), entry.clone());
                    let page = cx.new(|cx| {
                        Surface::new(
                            key,
                            &host,
                            move |bridge, window, cx| {
                                bridge.render_extension(&kind, &entry, window, cx)
                            },
                            cx,
                        )
                    });
                    self.pages.push((key.clone(), page.clone()));
                    page
                }
            };
            pages.push(page);
        }
        // 撤掉的贡献：页拿掉，条目摘掉
        self.pages.retain(|(key, page)| {
            let kept = entries.iter().any(|(k, _)| k == key);
            if !kept {
                page.clone().update(cx, |page, cx| page.hide_nav(cx));
            }
            kept
        });
        let selected = entries
            .iter()
            .position(|(key, _)| Some(key) == self.selected.as_ref())
            .unwrap_or(0);
        // 头一回没有选中记录，显示的是第一页：记下来，切走时才知道该摘谁的条目
        self.selected = Some(self.keys[selected].clone());

        let views = Rc::new(pages);
        let this = cx.entity();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                TabSet::new(
                    self.palette,
                    ElementId::Name(self.kind.clone().into()),
                    labels.into_iter().map(TabItem::new).collect(),
                )
                .selected(selected)
                .style(self.variant)
                .on_change(move |ix, _, cx| this.update(cx, |this, cx| this.select(ix, cx)))
                .content(move |ix, _, _| views[ix].clone().into_any_element())
                .fill(),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Theme;
    use pluginkit::PluginHost;

    fn entry(id: &str, opts: serde_json::Value) -> ExtensionEntry {
        ExtensionEntry {
            kind: "settings_section".into(),
            plugin_id: "p".into(),
            id: id.into(),
            fn_name: "render".into(),
            opts,
        }
    }

    /// 页签标题：`opts.label`，没有就是登记 id，匿名登记是插件名加序号。
    #[test]
    fn tab_label_prefers_opts_then_id_then_plugin_name() {
        let host = PluginHost::new(Default::default(), Default::default());
        host.load_source(
            "id = \"p\"\nname = \"设置\"\npermissions = []\n",
            "fn plugin_init() {}",
        )
        .unwrap();
        let bridge = UiBridge::new(host, Theme::default());

        let label = |id: &str, opts: serde_json::Value| label_of(&bridge, &entry(id, opts), 3);
        assert_eq!(
            label("general", serde_json::json!({ "label": "通用" })),
            "通用"
        );
        assert_eq!(
            label("general", serde_json::json!({ "label": "" })),
            "general"
        );
        assert_eq!(label("general", serde_json::json!({})), "general");
        assert_eq!(label("", serde_json::json!({})), "设置 #3");
    }
}
