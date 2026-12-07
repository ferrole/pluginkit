//! 单独重绘的插件界面：渲染时借宿主视图（[`HostView`]），可聚焦控件收进
//! 它自己的导航表。portal 里的面板、页签的内容框都是这一个办法。
//!
//! 子视图是在布局阶段各自渲染的，那时宿主视图没有被租用，所以界面能在
//! 自己的更新里 `update` 宿主视图：插件函数、控件实体、事件回投和宿主
//! 自己渲染时完全一样。

use std::cell::RefCell;
use std::rc::Rc;

use gpui_kit::{AnyElement, App, Context, Entity, IntoElement, Render, WeakEntity, Window, div};

use crate::bridge::UiBridge;
use crate::render::{HostView, NavItem};

/// 借到桥之后画什么：拿得到宿主的桥，`cx` 是宿主视图的上下文。
pub type Draw<H> = dyn Fn(&mut UiBridge, &mut Window, &mut Context<H>) -> AnyElement;

/// 借到整个宿主视图之后画什么：要用宿主自己的状态画时用这个。
pub(crate) type Whole<H> = dyn Fn(&mut H, &mut Window, &mut Context<H>) -> AnyElement;

/// 借宿主视图画的一块界面，放进哪儿都行（页签的内容框、宿主界面的某一块）。
pub struct Surface<H: HostView> {
    key: String,
    draw: Rc<Draw<H>>,
    host: WeakEntity<H>,
    nav: Rc<RefCell<Vec<NavItem>>>,
}

impl<H: HostView> Surface<H> {
    pub fn new(
        key: impl Into<String>,
        host: &Entity<H>,
        draw: impl Fn(&mut UiBridge, &mut Window, &mut Context<H>) -> AnyElement + 'static,
        cx: &mut Context<Self>,
    ) -> Self {
        follow(cx, host);
        Self {
            key: key.into(),
            draw: Rc::new(draw),
            host: host.downgrade(),
            nav: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// 界面名，同 [`UiBridge::set_surface_nav`]。
    pub fn key(&self) -> &str {
        &self.key
    }

    /// 这块界面不显示了：摘掉它的导航条目。
    pub fn hide_nav(&self, cx: &mut App) {
        hide_nav(&self.host, &self.key, cx);
    }
}

impl<H: HostView> Render for Surface<H> {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        draw(&self.host, &self.key, &self.nav, window, cx, &self.draw)
    }
}

/// 宿主视图重绘（事件泵派发完、宿主自己改了状态）时界面跟着重绘。
pub(crate) fn follow<H: HostView, T: 'static>(cx: &mut Context<T>, host: &Entity<H>) {
    cx.observe(host, |_, _, cx| cx.notify()).detach();
}

/// 借宿主视图画 `surface`：这一次登记的可聚焦控件收进它自己的表 `nav`。
pub(crate) fn draw<H: HostView>(
    host: &WeakEntity<H>,
    surface: &str,
    nav: &Rc<RefCell<Vec<NavItem>>>,
    window: &mut Window,
    cx: &mut App,
    draw: &Rc<Draw<H>>,
) -> AnyElement {
    let Some(host) = host.upgrade() else {
        return div().into_any_element();
    };
    host.update(cx, |host, cx| {
        let draw = Rc::clone(draw);
        host.bridge_mut().render_surface(
            surface,
            Rc::clone(nav),
            window,
            cx,
            move |bridge, window, cx| draw(bridge, window, cx),
        )
    })
}

/// 摘导航条目要改桥，而界面被告知不显示时宿主视图可能正被租用（对账把
/// 面板移出排布就跑在宿主的更新里），挪到这一轮更新之后。
pub(crate) fn hide_nav<H: HostView>(host: &WeakEntity<H>, surface: &str, cx: &mut App) {
    let Some(host) = host.upgrade() else {
        return;
    };
    let surface = surface.to_string();
    cx.defer(move |cx| {
        host.update(cx, |host, _| host.bridge_mut().hide_surface(&surface));
    });
}

/// 借整个宿主视图画：`draw` 里宿主的字段随便用，插件相关的条目由它自己
/// 调桥渲染、自己收（[`UiBridge::render_surface`]）。
pub(crate) fn borrow<H: HostView>(
    host: &WeakEntity<H>,
    window: &mut Window,
    cx: &mut App,
    draw: &Rc<Whole<H>>,
) -> AnyElement {
    let Some(host) = host.upgrade() else {
        return div().into_any_element();
    };
    host.update(cx, |host, cx| draw(host, window, cx))
}
