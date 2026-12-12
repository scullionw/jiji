//! Shared shell for focused, scrollable dialogs with a fixed footer.
use crate::app::app;
use crate::theme::{theme, Theme};
use crate::ui::focus::Trap;
use crate::ui::{
    h_flex, icon, icon_btn, kbd, popover, scrollbar, truncated, v_flex, IconName, NodeExt as _,
    ScrollY as _, TextInput,
};
use gpui::{
    actions, div, prelude::*, px, App, Context, Div, Entity, FontWeight, KeyBinding, MouseButton,
    Role, ScrollHandle, SharedString, Stateful, Window,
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

fn backdrop(opacity: f32, cx: &App) -> Div {
    div()
        .absolute()
        .inset_0()
        .flex()
        .justify_center()
        .bg(Theme::fade(theme(cx).bg0, opacity))
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, _, cx| close(cx))
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
}

pub(super) fn show(panel: Stateful<Div>, trap: &Trap, cx: &App) -> Div {
    backdrop(0.4, cx).items_center().child(trap.hold(panel))
}

actions!(picker, [Up, Down, Hold]);

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", Up, Some("Picker")),
        KeyBinding::new("down", Down, Some("Picker")),
        KeyBinding::new("tab", Hold, Some("Picker")),
        KeyBinding::new("shift-tab", Hold, Some("Picker")),
    ]);
}

/// Both pickers open from the title bar and keep focus in the input.
pub(super) fn picker<T: 'static>(
    (id, width, height): (&'static str, f32, f32),
    input: &Entity<TextInput>,
    list: Stateful<Div>,
    scroll: &ScrollHandle,
    travel: fn(&mut T, isize, &mut Context<T>),
    window: &Window,
    cx: &Context<T>,
) -> Stateful<Div> {
    let t = theme(cx);
    let viewport = window.viewport_size();
    popover(cx)
        .id(id)
        .role(Role::Dialog)
        .a11y(|node| node.set_modal())
        .key_context("Picker")
        .on_action(cx.listener(move |this, _: &Up, _, cx| travel(this, -1, cx)))
        .on_action(cx.listener(move |this, _: &Down, _, cx| travel(this, 1, cx)))
        .on_action(|_: &Hold, _, _| {})
        .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
        .w(px((f32::from(viewport.width) - 96.).min(width)))
        .max_h(px((f32::from(viewport.height) * 0.72).min(height)))
        .flex()
        .flex_col()
        .rounded(px(10.))
        .overflow_hidden()
        .child(
            h_flex()
                .flex_shrink_0()
                .gap(px(12.))
                .h(px(48.))
                .px(px(16.))
                .border_b_1()
                .border_color(t.border2)
                .child(icon(IconName::Search, 15., t.text3))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(15.))
                        .line_height(px(22.))
                        .child(input.clone()),
                )
                .child(kbd("esc", cx)),
        )
        .child(
            v_flex()
                .relative()
                .flex_1()
                .min_h_0()
                .child(list)
                .child(scrollbar("picker-scroll", scroll)),
        )
}

pub(super) fn show_picker(panel: Stateful<Div>, cx: &App) -> Div {
    backdrop(0.3, cx).items_start().pt(px(4.)).child(panel)
}
