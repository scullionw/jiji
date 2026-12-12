//! Shared shell for focused, scrollable dialogs with a fixed footer.
use crate::app::app;
use crate::theme::{theme, Theme};
use crate::ui::focus::Trap;
use crate::ui::{
    h_flex, icon_btn, popover, scrollbar, truncated, v_flex, IconName, NodeExt as _, ScrollY as _,
};
use gpui::{
    div, prelude::*, px, App, Div, FontWeight, MouseButton, Role, ScrollHandle, SharedString,
    Stateful, Window,
};

pub(super) fn close(cx: &mut App) {
    app(cx).update(cx, |model, cx| model.close_overlay(cx));
}

pub(super) fn heading(title: impl Into<SharedString>, cx: &App) -> Div {
    let t = theme(cx);
    h_flex()
        .flex_shrink_0()
        .h(px(46.))
        .px(px(12.))
        .gap(px(8.))
        .border_b_1()
        .border_color(t.border2)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .font_weight(FontWeight::SEMIBOLD)
                .child(truncated(title.into())),
        )
}

pub(super) fn panel(
    bar: Div,
    content: Div,
    scroll: &ScrollHandle,
    window: &Window,
    cx: &App,
) -> Stateful<Div> {
    let viewport = window.viewport_size();
    popover(cx)
        .id("dialog")
        .role(Role::Dialog)
        .a11y(|node| node.set_modal())
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .w(px((f32::from(viewport.width) - 72.).min(720.)))
        .max_h(viewport.height * 0.84)
        .flex()
        .flex_col()
        .overflow_hidden()
        .child(
            bar.child(
                icon_btn("close", IconName::Close)
                    .tooltip("Close · Esc")
                    .on_click(|_, _, cx| close(cx)),
            ),
        )
        .child(
            v_flex()
                .relative()
                .min_h_0()
                .child(
                    v_flex()
                        .id("dialog-list")
                        .min_h_0()
                        .scroll_y()
                        .track_scroll(scroll)
                        .child(content),
                )
                .child(scrollbar("dialog-scroll", scroll)),
        )
}

pub(super) fn show(panel: Stateful<Div>, trap: &Trap, cx: &App) -> Div {
    let t = theme(cx);
    div()
        .absolute()
        .inset_0()
        .flex()
        .justify_center()
        .items_center()
        .bg(Theme::fade(t.bg0, 0.4))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| close(cx))
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .child(trap.hold(panel))
}
