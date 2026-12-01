//! Tab strips: the document model of the workbench.

use gpui_kit::{
    App, MouseButton, Rgba, SharedString, Window, div, prelude::*, px,
};
use gpui_kit::assets::IconName;

use crate::theme::{FONT_UI, TABBAR_HEIGHT, palette};
use crate::widget::controls::icon;

#[derive(Clone)]
pub struct TabItem {
    pub id: SharedString,
    pub title: SharedString,
    pub detail: Option<SharedString>,
    pub icon: IconName,
    pub color: Rgba,
    pub closable: bool,
    pub pinned: bool,
}

impl TabItem {
    pub fn new(id: impl Into<SharedString>, title: impl Into<SharedString>, icon: IconName, color: Rgba) -> TabItem {
        TabItem {
            id: id.into(),
            title: title.into(),
            detail: None,
            icon,
            color,
            closable: true,
            pinned: false,
        }
    }

    pub fn detail(mut self, detail: impl Into<SharedString>) -> TabItem {
        self.detail = Some(detail.into());
        self
    }

    pub fn pinned(mut self) -> TabItem {
        self.pinned = true;
        self
    }

    pub fn pinned_maybe(mut self, yes: bool) -> TabItem {
        self.pinned = yes;
        self
    }
}

/// The workbench tab strip.
pub fn tab_strip<OnSelect, OnClose>(
    cx: &App,
    tabs: &[TabItem],
    active: Option<&str>,
    on_select: OnSelect,
    on_close: OnClose,
) -> impl IntoElement
where
    OnSelect: Fn(SharedString, &mut Window, &mut App) + Clone + 'static,
    OnClose: Fn(SharedString, &mut Window, &mut App) + Clone + 'static,
{
    let p = palette(cx);
    div()
        .flex()
        .flex_row()
        .items_end()
        .h(px(TABBAR_HEIGHT))
        .w_full()
        .flex_shrink_0()
        .bg(p.bg)
        .border_b_1()
        .border_color(p.border)
        .overflow_hidden()
        .children(tabs.iter().map(|tab| {
            let is_active = active.map(|a| a == tab.id.as_ref()).unwrap_or(false);
            let on_select = on_select.clone();
            let on_close = on_close.clone();
            let id = tab.id.clone();
            let close_id = tab.id.clone();
            div()
                .id(SharedString::from(format!("tab-{}", tab.id)))
                .flex()
                .items_center()
                .gap(px(7.0))
                .h(px(TABBAR_HEIGHT - 1.0))
                .max_w(px(230.0))
                .px(px(10.0))
                .flex_shrink_0()
                .cursor_pointer()
                .border_t_2()
                .border_color(if is_active { tab.color } else { gpui_kit::rgba(0x00000000) })
                .when(is_active, |el| el.bg(p.panel))
                .when(!is_active, |el| el.hover(|s| s.bg(p.panel)))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    on_select(id.clone(), window, cx);
                })
                .child(icon(tab.icon, 13.0, if is_active { tab.color } else { p.text_faint }))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_family(FONT_UI)
                                .text_color(if is_active { p.text } else { p.text_muted })
                                .child(tab.title.clone()),
                        )
                        .when_some(tab.detail.clone(), |el, detail| {
                            el.child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(p.text_faint)
                                    .child(detail),
                            )
                        }),
                )
                .when(tab.closable && !tab.pinned, |el| {
                    el.child(
                        div()
                            .id(SharedString::from(format!("close-{}", close_id)))
                            .flex()
                            .items_center()
                            .justify_center()
                            .w(px(18.0))
                            .h(px(18.0))
                            .rounded(px(4.0))
                            .hover(|s| s.bg(p.active))
                            .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                                cx.stop_propagation();
                                on_close(close_id.clone(), window, cx);
                            })
                            .child(icon(IconName::X, 11.0, p.text_faint)),
                    )
                })
        }))
}

/// A segmented control for switching panes inside a detail view.
pub fn segmented(
    cx: &App,
    items: &[(&'static str, &'static str)],
    active: usize,
    on_select: std::rc::Rc<dyn Fn(&usize, &mut Window, &mut App)>,
) -> impl IntoElement
{
    let p = palette(cx);
    div()
        .flex()
        .items_center()
        .gap(px(2.0))
        .p(px(2.0))
        .rounded(px(6.0))
        .bg(p.panel)
        .border_1()
        .border_color(p.border)
        .children(items.iter().enumerate().map(|(index, (label, _id))| {
            let on_select = on_select.clone();
            let is_active = index == active;
            div()
                .id(SharedString::from(format!("seg-{}-{index}", items.len())))
                .flex()
                .items_center()
                .h(px(22.0))
                .px(px(9.0))
                .rounded(px(4.0))
                .text_size(px(11.0))
                .cursor_pointer()
                .when(is_active, |el| {
                    el.bg(p.elevated).text_color(p.text).font_weight(gpui_kit::FontWeight::MEDIUM)
                })
                .when(!is_active, |el| el.text_color(p.text_muted).hover(|s| s.text_color(p.text)))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    on_select(&index, window, cx);
                })
                .child(*label)
        }))
}
