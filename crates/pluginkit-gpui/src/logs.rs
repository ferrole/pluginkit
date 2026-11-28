//! 插件日志面板（devtools P1-C，见 docs/plugin-system/prd/plugin-devtools.md）。
//!
//! 宿主持一个 [`LogsView`]，每帧把 `PluginHost::take_logs()` 的新条目
//! push 进来（pluginkit 侧 LogRing 已是全局环形缓冲，这里只做展示层
//! 的第二级缓冲，cap 独立可调）。渲染为滚动列表：时间 + 级别 chip +
//! 插件标签 + 消息；支持最低级别过滤、点击插件标签单插件过滤、清空。
//!
//! 自动吸底：只要用户还停留在列表底部，新日志到达就跟着滚到底；
//! 用户向上翻阅时不打扰（回到底部重新吸住）。与 dock 的内置
//! 「插件日志」tab（[`crate::dock::LOGS_TAB_ID`]）配套。

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;

use chrono::{Local, TimeZone};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::{
    AppContext, ClickEvent, Context, Entity, InteractiveElement, IntoElement, ParentElement,
    ScrollHandle, SharedString, StatefulInteractiveElement, Styled, Window, div, px, rgb, rgba,
};

use pluginkit::{LogEntry, LogLevel};

use crate::theme::Theme;

/// 内置日志 tab 在 dock 里的 id（宿主也可拿它做 active_tab 预设）。
pub const LOGS_TAB_ID: &str = "@logs";

/// 缺省展示缓冲：与 pluginkit LogRing 同量级。
const DEFAULT_CAP: usize = 400;

struct LogsInner {
    entries: RefCell<VecDeque<LogEntry>>,
    cap: usize,
    scroll: ScrollHandle,
    /// 最低显示级别（Info=全部）。
    min_level: Cell<LogLevel>,
    /// 单插件过滤（None = 全部）。
    plugin_filter: RefCell<Option<String>>,
    /// 搜索子串（不区分大小写；与级别/插件过滤叠加）。真源是搜索框
    /// Input 实体，这里镜像一份供过滤/程序读（见 [`LogsView::search`]）。
    search: RefCell<String>,
    /// 搜索框 Input 实体 + 事件订阅（惰性建：LogsView::new 在无 window/
    /// cx 的宿主初始化期构造，InputState 必须等首个 render 帧才建）。
    /// Subscription drop 即退订，随槽存活。
    search_box: RefCell<Option<(Entity<InputState>, gpui_kit::Subscription)>>,
}

/// 克隆共享的日志视图状态（宿主持有一份即可）。
#[derive(Clone)]
pub struct LogsView {
    inner: Rc<LogsInner>,
}

impl Default for LogsView {
    fn default() -> Self {
        Self::new(DEFAULT_CAP)
    }
}

fn level_rank(level: LogLevel) -> u8 {
    match level {
        LogLevel::Info => 0,
        LogLevel::Warn => 1,
        LogLevel::Error => 2,
    }
}

fn level_label(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Info => "INFO",
        LogLevel::Warn => "WARN",
        LogLevel::Error => "ERR",
    }
}

/// 日志级别 → (级别 chip 色, 正文色)。色值全部来自 Theme——原先 WARN
/// 行的 0xE5A50A 是硬编码字面量（主题化时收编为 Theme.warn），其余两
/// 级沿用主题的 muted/danger。单拎纯函数是为了可单测（渲染路径要开
/// gpui 窗口）：cap/过滤/选色三条行为各自有测试钉住。
fn level_colors(theme: &Theme, level: LogLevel) -> (u32, u32) {
    match level {
        LogLevel::Info => (theme.text_muted, theme.text_muted),
        LogLevel::Warn => (theme.warn, theme.text),
        LogLevel::Error => (theme.danger, theme.danger),
    }
}

/// epoch 毫秒 → 本地 `HH:MM:SS`。
fn fmt_time(ts_ms: i64) -> String {
    let secs = ts_ms.div_euclid(1000);
    let ms = ts_ms.rem_euclid(1000);
    let t = Local
        .timestamp_opt(secs, (ms.max(0) as u32) * 1_000_000)
        .single();
    match t {
        Some(t) => t.format("%H:%M:%S%.3f").to_string(),
        None => "--:--:--".into(),
    }
}

/// 搜索匹配（纯函数，可单测）：不区分大小写子串，消息体、插件 id 与
/// 结构化 kv（紧凑 JSON 序列化文本）都参与匹配（按插件名搜日志是高频
/// 操作，单独多一个框太重；kv 文本纳入匹配则「按字段值搜」免费获得）。
/// 空串恒命中。命中范围故意不含时间戳/级别——搜索是找内容，不是按时间
/// 定位。
fn matches_search(entry: &LogEntry, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let needle = needle.to_lowercase();
    entry.message.to_lowercase().contains(&needle)
        || entry.plugin_id.to_lowercase().contains(&needle)
        || entry
            .kv
            .as_ref()
            .is_some_and(|kv| kv.to_string().to_lowercase().contains(&needle))
}

/// 导出行文本（「复制全部」用）：`HH:MM:SS LEVEL [插件] 消息`，与面板
/// 展示列一致，粘贴出去即可读。
fn entry_line(entry: &LogEntry) -> String {
    format!(
        "{} {} [{}] {}",
        fmt_time(entry.ts_ms),
        level_label(entry.level),
        entry.plugin_id,
        entry.message
    )
}

impl LogsView {
    pub fn new(cap: usize) -> Self {
        Self {
            inner: Rc::new(LogsInner {
                entries: RefCell::new(VecDeque::with_capacity(cap)),
                cap,
                scroll: ScrollHandle::new(),
                min_level: Cell::new(LogLevel::Info),
                plugin_filter: RefCell::new(None),
                search: RefCell::new(String::new()),
                search_box: RefCell::new(None),
            }),
        }
    }

    /// 追加日志（通常每帧喂 `take_logs()` 的返回值）。
    pub fn push<I: IntoIterator<Item = LogEntry>>(&self, entries: I) {
        let mut buf = self.inner.entries.borrow_mut();
        for e in entries {
            if buf.len() >= self.inner.cap {
                buf.pop_front();
            }
            buf.push_back(e);
        }
    }

    pub fn clear(&self) {
        self.inner.entries.borrow_mut().clear();
    }

    /// 当前缓冲条数（宿主可用来显示未读徽标之类）。
    pub fn entry_count(&self) -> usize {
        self.inner.entries.borrow().len()
    }

    /// 当前搜索子串（宿主侧读取/测试用）。
    pub fn search(&self) -> String {
        self.inner.search.borrow().clone()
    }

    /// 程序化设置搜索子串（tests/宿主脚本用；UI 上的输入经搜索框实体
    /// 走同一镜像）。注意：不回写搜索框实体——搜索框只在首个 render 帧
    /// 后才存在，程序化设值是给无 UI 场景的旁路。
    pub fn set_search(&self, q: &str) {
        *self.inner.search.borrow_mut() = q.to_string();
    }

    /// 渲染（宿主 render 里调用）。`view` 用于过滤按钮点击后 notify 宿主。
    /// `theme` 为宿主当前主题快照（dock 每帧从桥的共享引用读出后传入）。
    /// `window` 供搜索框 Input 实体惰性创建（InputState 构造需要窗口）。
    ///
    /// 手柄 nav 说明：搜索框**故意不进 NavRegistry**（roadmap §4.6 议题
    /// 留待后续）——文本输入与手柄按键冲突，需接 padnav text 键盘模块
    /// （宿主侧），本期鼠标/物理键盘可用即可。
    pub fn render<V: 'static>(
        &self,
        theme: &Theme,
        view: &Entity<V>,
        window: &mut Window,
        cx: &mut Context<V>,
    ) -> gpui_kit::AnyElement {
        // 'static 点击闭包捕获克隆（LogsView = Rc 共享，零拷贝语义）
        let this = self.clone();
        let hairline = rgba(theme.hairline_rgba());
        // hover 文字色先取值（hover 回调是 'static，不能借 &Theme）
        let hover_text = rgb(theme.text);
        let notify = {
            let view = view.clone();
            Rc::new(
                move |_: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
                    view.update(cx, |_, cx| cx.notify());
                },
            )
        };

        // ---- 搜索框（roadmap §4.6）----
        // 实体惰性建（InputState 需要 window/cx）；InputEvent::Change 每次
        // 按键都发，输入即过滤。镜像进 inner.search 供过滤与程序读取。
        let search_entity = match &mut *self.inner.search_box.borrow_mut() {
            Some((e, _)) => e.clone(),
            slot @ None => {
                let entity = cx.new(|cx| InputState::new(window, cx).placeholder("搜索…"));
                let sub = cx.subscribe(&entity, {
                    let view = view.clone();
                    let this = self.clone();
                    move |_this, entity, event: &InputEvent, cx| {
                        if matches!(event, InputEvent::Change) {
                            *this.inner.search.borrow_mut() = entity.read(cx).value().to_string();
                            view.update(cx, |_, cx| cx.notify());
                        }
                    }
                });
                *slot = Some((entity.clone(), sub));
                entity
            }
        };

        // ---- 过滤后的可见条目 ----
        let min = self.inner.min_level.get();
        let pf = self.inner.plugin_filter.borrow().clone();
        let search = self.inner.search.borrow().clone();
        let visible: Vec<LogEntry> = self
            .inner
            .entries
            .borrow()
            .iter()
            .filter(|e| level_rank(e.level) >= level_rank(min))
            .filter(|e| pf.as_ref().is_none_or(|p| &e.plugin_id == p))
            .filter(|e| matches_search(e, &search))
            .cloned()
            .collect();

        // 吸底判定要在改 offset 之前读：用户在底部 → 新日志跟随；
        // 用户上翻了 → 不拖动（max_offset 来自上一帧布局，一帧滞后收敛）。
        let scroll = &self.inner.scroll;
        let at_bottom = scroll.offset().y >= scroll.max_offset().y - px(4.0);

        // ---- 行渲染 ----
        let mut rows = div().flex().flex_col().gap(px(1.0));
        if visible.is_empty() {
            rows = rows.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(theme.text_muted))
                    .child("（暂无日志）"),
            );
        }
        for e in &visible {
            let (chip_color, msg_color) = level_colors(theme, e.level);
            let show_plugin_tag = pf.is_none(); // 单插件视图下标签冗余
            let mut row = div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(6.0))
                .text_size(px(11.0));
            row = row.child(
                div()
                    .flex_shrink_0()
                    .text_color(rgb(theme.text_muted))
                    .child(fmt_time(e.ts_ms)),
            );
            row = row.child(
                div()
                    .flex_shrink_0()
                    .min_w(px(28.0))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(rgb(chip_color))
                    .child(level_label(e.level)),
            );
            if show_plugin_tag {
                let pid = e.plugin_id.clone();
                let is_filtered = pf.as_ref() == Some(&pid);
                let notify2 = notify.clone();
                let this2 = this.clone();
                let pid_click = pid.clone();
                row = row.child(
                    div()
                        .id(SharedString::from(format!("logs-plugin-{pid}")))
                        .cursor_pointer()
                        .flex_shrink_0()
                        .max_w(px(120.0))
                        .truncate()
                        .rounded(px(3.0))
                        .px(px(3.0))
                        .text_color(rgb(if is_filtered {
                            theme.text
                        } else {
                            theme.accent
                        }))
                        .hover(|s| s.text_color(hover_text))
                        .on_click(move |e, w, cx| {
                            // 点击标签 = 只看该插件；再点一次恢复全部
                            if is_filtered {
                                *this2.inner.plugin_filter.borrow_mut() = None;
                            } else {
                                *this2.inner.plugin_filter.borrow_mut() = Some(pid_click.clone());
                            }
                            notify2(e, w, cx);
                        })
                        .child(pid),
                );
            }
            row = row.child(
                div()
                    .min_w_0()
                    .flex_1()
                    .text_color(rgb(msg_color))
                    .child(e.message.clone()),
            );
            rows = rows.child(row);
            // 结构化 kv（roadmap §4.6 log_kv）：消息行下渲染紧凑 chips
            //（key=value 小字、muted 色、hairline 底），横排自动换行。
            // 不做字段点击过滤（后置）；长值交给 truncate 截断防撑爆行宽。
            if let Some(obj) = e.kv.as_ref().and_then(serde_json::Value::as_object)
                && !obj.is_empty()
            {
                let mut kv_row = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(4.0))
                    .px(px(4.0))
                    .py(px(1.0));
                for (k, v) in obj {
                    // 字符串值去引号直显，其余紧凑 JSON（与存储检查器同口径）
                    let val = match v {
                        serde_json::Value::String(s) => s.clone(),
                        other => other.to_string(),
                    };
                    kv_row = kv_row.child(
                        div()
                            .rounded(px(3.0))
                            .px(px(4.0))
                            .py(px(1.0))
                            .max_w(px(220.0))
                            .truncate()
                            .text_size(px(10.0))
                            .text_color(rgb(theme.text_muted))
                            .bg(rgba(theme.hairline_rgba()))
                            .child(format!("{k}={val}")),
                    );
                }
                rows = rows.child(kv_row);
            }
        }

        // ---- 过滤按钮组 + 搜索框 + 复制全部 + 清空 ----
        let mut filter_bar = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(2.0))
            .h(px(24.0))
            .px(px(6.0))
            .border_b_1()
            .border_color(hairline)
            .child(
                // 搜索框：与级别/插件过滤叠加；宽度固定不伸缩（过滤按钮
                // 优先占位）。不进 nav 表——见 render 文档。
                Input::new(&search_entity)
                    .w(px(140.0))
                    .h(px(20.0))
                    .text_size(px(11.0)),
            );
        for (lv, label) in [
            (LogLevel::Info, "全部"),
            (LogLevel::Warn, "≥WARN"),
            (LogLevel::Error, "仅错误"),
        ] {
            let active = this.inner.min_level.get() == lv;
            let notify2 = notify.clone();
            let this2 = this.clone();
            filter_bar = filter_bar.child(
                div()
                    .id(SharedString::from(format!("logs-filter-{label}")))
                    .cursor_pointer()
                    .rounded(px(4.0))
                    .px(px(5.0))
                    .py(px(1.0))
                    .text_size(px(10.0))
                    .text_color(rgb(if active { theme.text } else { theme.text_muted }))
                    .hover(|s| s.text_color(hover_text))
                    .on_click(move |e, w, cx| {
                        this2.inner.min_level.set(lv);
                        notify2(e, w, cx);
                    })
                    .child(label),
            );
        }
        if let Some(p) = pf.clone() {
            let notify2 = notify.clone();
            let this2 = this.clone();
            filter_bar = filter_bar.child(
                div()
                    .id(SharedString::from("logs-filter-clear"))
                    .cursor_pointer()
                    .rounded(px(4.0))
                    .px(px(5.0))
                    .text_size(px(10.0))
                    .text_color(rgb(theme.accent))
                    .on_click(move |e, w, cx| {
                        *this2.inner.plugin_filter.borrow_mut() = None;
                        notify2(e, w, cx);
                    })
                    .child(format!("只看: {p} ✕")),
            );
        }
        let count = visible.len();
        filter_bar = filter_bar
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .text_size(px(10.0))
                    .text_color(rgb(theme.text_muted))
                    .child(format!("{count} 条")),
            )
            .child(
                // 复制全部：按**当前过滤结果**拷剪贴板（点击时重新算过滤，
                // 而不是渲染期缓存文本——复制到的永远是此刻所见）
                div()
                    .id(SharedString::from("logs-copy"))
                    .cursor_pointer()
                    .rounded(px(4.0))
                    .px(px(5.0))
                    .text_size(px(10.0))
                    .text_color(rgb(theme.text_muted))
                    .hover(|s| s.text_color(hover_text))
                    .on_click({
                        let notify2 = notify.clone();
                        let this2 = this.clone();
                        move |e, w, cx| {
                            let min = this2.inner.min_level.get();
                            let pf = this2.inner.plugin_filter.borrow().clone();
                            let q = this2.inner.search.borrow().clone();
                            let text: String = this2
                                .inner
                                .entries
                                .borrow()
                                .iter()
                                .filter(|e| level_rank(e.level) >= level_rank(min))
                                .filter(|e| pf.as_ref().is_none_or(|p| &e.plugin_id == p))
                                .filter(|e| matches_search(e, &q))
                                .map(entry_line)
                                .collect::<Vec<_>>()
                                .join("\n");
                            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                            notify2(e, w, cx);
                        }
                    })
                    .child("复制全部"),
            )
            .child(
                div()
                    .id(SharedString::from("logs-clear"))
                    .cursor_pointer()
                    .rounded(px(4.0))
                    .px(px(5.0))
                    .text_size(px(10.0))
                    .text_color(rgb(theme.text_muted))
                    .hover(|s| s.text_color(hover_text))
                    .on_click({
                        let notify2 = notify.clone();
                        let this2 = this.clone();
                        move |e, w, cx| {
                            this2.clear();
                            notify2(e, w, cx);
                        }
                    })
                    .child("清空"),
            );

        // 新日志到达且用户在底部 → 跟随到底（一帧滞后的 max 已够用）
        if at_bottom {
            let max = scroll.max_offset();
            scroll.set_offset(gpui_kit::point(px(0.0), max.y));
        }

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(filter_bar)
            .child(
                div()
                    .id("logs-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.inner.scroll)
                    .px(px(8.0))
                    .py(px(4.0))
                    .child(rows),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(level: LogLevel, plugin: &str, msg: &str) -> LogEntry {
        LogEntry {
            ts_ms: 0,
            plugin_id: plugin.into(),
            level,
            message: msg.into(),
            kv: None,
        }
    }

    #[test]
    fn cap_evicts_oldest() {
        let v = LogsView::new(3);
        for i in 0..5 {
            v.push([entry(LogLevel::Info, "p", &format!("m{i}"))]);
        }
        assert_eq!(v.entry_count(), 3);
        let buf = v.inner.entries.borrow();
        assert_eq!(buf.front().unwrap().message, "m2");
        assert_eq!(buf.back().unwrap().message, "m4");
    }

    #[test]
    fn level_and_plugin_filters() {
        let v = LogsView::default();
        v.push([
            entry(LogLevel::Info, "a", "i1"),
            entry(LogLevel::Warn, "b", "w1"),
            entry(LogLevel::Error, "a", "e1"),
        ]);
        v.inner.min_level.set(LogLevel::Warn);
        assert_eq!(v.entry_count(), 3); // push 不过滤，只展示过滤
        let vis: Vec<_> = v
            .inner
            .entries
            .borrow()
            .iter()
            .filter(|e| level_rank(e.level) >= 1)
            .cloned()
            .collect();
        assert_eq!(vis.len(), 2);
        *v.inner.plugin_filter.borrow_mut() = Some("a".into());
        let vis: Vec<_> = v
            .inner
            .entries
            .borrow()
            .iter()
            .filter(|e| level_rank(e.level) >= 1 && e.plugin_id == "a")
            .cloned()
            .collect();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].message, "e1");
    }

    #[test]
    fn level_colors_come_from_theme() {
        // WARN 行走 Theme.warn（原硬编码 0xE5A50A 收编），正文用主题正文
        // 色；Info=弱化、Error=danger 的映射不变（cap/过滤行为由上面两个
        // 测试钉住，这里钉选色）。
        let t = Theme::default();
        assert_eq!(
            level_colors(&t, LogLevel::Info),
            (t.text_muted, t.text_muted)
        );
        assert_eq!(level_colors(&t, LogLevel::Warn), (t.warn, t.text));
        assert_eq!(level_colors(&t, LogLevel::Error), (t.danger, t.danger));
    }

    #[test]
    fn search_overlays_level_and_plugin_filters() {
        // 搜索（roadmap §4.6）：不区分大小写子串，与级别/插件过滤**叠加**
        //（AND），消息体与插件 id 都参与匹配，空串恒命中
        let v = LogsView::default();
        v.push([
            entry(LogLevel::Info, "scraper", "抓取完成 12 条"),
            entry(LogLevel::Warn, "scraper", "抓取超时"),
            entry(LogLevel::Error, "pico8", " cartridge not found"),
            entry(LogLevel::Error, "nes", "超时等待输入"),
        ]);

        // 不区分大小写 + 消息体匹配
        assert!(matches_search(
            &entry(LogLevel::Info, "x", "Cartridge NOT found"),
            "cartridge"
        ));
        assert!(matches_search(
            &entry(LogLevel::Info, "x", "抓取完成"),
            "抓取"
        ));
        // 插件 id 也参与匹配
        assert!(matches_search(
            &entry(LogLevel::Info, "scraper", "任意"),
            "SCRA"
        ));
        // 空串恒命中
        assert!(matches_search(&entry(LogLevel::Error, "nes", ""), ""));
        // 不匹配
        assert!(!matches_search(
            &entry(LogLevel::Info, "nes", "正常"),
            "超时"
        ));

        // 叠加语义：级别 Error + 搜索「超时」→ pico8 的 cartridge 不匹配
        // 消息体但 pico8……这里用搜索「超时」命中 Error 级两条中的 nes 一条
        v.inner.min_level.set(LogLevel::Error);
        v.set_search("超时");
        let vis: Vec<_> = v
            .inner
            .entries
            .borrow()
            .iter()
            .filter(|e| level_rank(e.level) >= level_rank(v.inner.min_level.get()))
            .filter(|e| matches_search(e, &v.inner.search.borrow()))
            .cloned()
            .collect();
        assert_eq!(vis.len(), 1);
        assert_eq!(vis[0].plugin_id, "nes");
        assert_eq!(vis[0].message, "超时等待输入");

        // 插件过滤再叠加：Error + 搜索「a」（scraper/pico8 的 id 都含 a）
        // → 消息体匹配 "not found" 的只有 pico8……直接验证三重 AND：
        v.set_search("a");
        *v.inner.plugin_filter.borrow_mut() = Some("pico8".into());
        let vis: Vec<_> = v
            .inner
            .entries
            .borrow()
            .iter()
            .filter(|e| level_rank(e.level) >= level_rank(v.inner.min_level.get()))
            .filter(|e| matches_search(e, &v.inner.search.borrow()))
            .filter(|e| e.plugin_id == "pico8")
            .cloned()
            .collect();
        assert_eq!(vis.len(), 1);
        assert!(vis[0].message.contains("not found"));
        // 清空搜索恢复
        v.set_search("");
        let vis: Vec<_> = v
            .inner
            .entries
            .borrow()
            .iter()
            .filter(|e| level_rank(e.level) >= level_rank(v.inner.min_level.get()))
            .filter(|e| matches_search(e, &v.inner.search.borrow()))
            .filter(|e| e.plugin_id == "pico8")
            .cloned()
            .collect();
        assert_eq!(vis.len(), 1);
    }

    #[test]
    fn entry_line_matches_panel_columns() {
        // 「复制全部」的行格式与面板列一致（时间 级别 [插件] 消息）
        let line = entry_line(&entry(LogLevel::Warn, "demo", "有情况"));
        assert!(line.ends_with("WARN [demo] 有情况"), "{line}");
        assert!(line.contains("--:--:--") || line.split(' ').next().unwrap().contains(':'));
    }

    #[test]
    fn search_matches_kv_field_values() {
        // 结构化 kv（roadmap §4.6 log_kv）：序列化文本参与匹配——按字段值
        // 搜日志免费获得；无 kv 条目不受影响。
        let mut e = entry(LogLevel::Info, "scraper", "抓取完成");
        e.kv = Some(serde_json::json!({ "count": 12, "source": "steam" }));
        // 字段值命中（数值与字符串值）
        assert!(matches_search(&e, "12"));
        assert!(matches_search(&e, "steam"));
        // 键名也命中（kv 的 key 在序列化文本里）
        assert!(matches_search(&e, "source"));
        // 不命中
        assert!(!matches_search(&e, "epic"));
        // 无 kv 条目：任意搜索词只看消息体/插件 id
        let plain = entry(LogLevel::Info, "scraper", "抓取完成");
        assert!(!matches_search(&plain, "steam"));
    }
}
