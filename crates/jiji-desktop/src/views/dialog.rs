//! Shared shell for focused, scrollable dialogs with a fixed footer.
use crate::app::app;
use crate::theme::{theme, Theme, TEXT_S, TEXT_XS};
use crate::ui::focus::Trap;
use crate::ui::{
    h_flex, icon, icon_btn, kbd, popover, scrollbar, truncated, v_flex, IconName, NodeExt as _,
    ScrollY as _, TextInput,
};
use gpui::{
    actions, div, prelude::*, px, App, Context, Div, Entity, FontWeight, KeyBinding, MouseButton,
    Role, ScrollHandle, SharedString, Stateful, Window,
};

pub(super) fn close(window: &Window, cx: &mut App) {
    dismiss(&app(window, cx), cx);
}

pub(super) fn dismiss(owner: &Entity<crate::app::AppModel>, cx: &mut App) {
    owner.update(cx, |model, cx| model.close_overlay(cx));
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
                    .on_click(|_, window, cx| close(window, cx)),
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
    let t = theme(cx);
    div()
        .absolute()
        .inset_0()
        .flex()
        .justify_center()
        .bg(if t.is_dark() {
            Theme::fade(t.bg0, opacity)
        } else {
            Theme::fade(t.text1, opacity * 0.46)
        })
        .occlude()
        .on_mouse_down(MouseButton::Left, |_, window, cx| close(window, cx))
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

/// Both pickers keep focus in the input and scroll only their results.
pub(super) fn picker<T: 'static>(
    (id, glyph, width, height): (&'static str, IconName, f32, f32),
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
        .rounded(px(12.))
        .overflow_hidden()
        .child(
            h_flex()
                .flex_shrink_0()
                .gap(px(12.))
                .h(px(52.))
                .rounded_t(px(11.))
                .bg(t.bg1)
                .px(px(16.))
                .border_b_1()
                .border_color(t.border2)
                .child(icon(glyph, 18., t.accent_strong))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(15.))
                        .line_height(px(22.))
                        .child(input.clone()),
                )
                .child(
                    kbd("esc", cx)
                        .id("picker-close")
                        .role(Role::Button)
                        .aria_label("Close")
                        .aria_keyshortcuts("Escape")
                        .cursor_pointer()
                        .hover(|style| style.bg(t.bg_hover).text_color(t.text1))
                        .on_click(|_, window, cx| close(window, cx)),
                ),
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

/// Keep the keys in the same place whether browsing commands or history.
pub(super) fn picker_footer(
    status: impl IntoElement,
    action: Option<&'static str>,
    cx: &App,
) -> Div {
    let t = theme(cx);
    h_flex()
        .min_h(px(36.))
        .flex_shrink_0()
        .gap(px(6.))
        .px(px(16.))
        .py(px(6.))
        .rounded_b(px(11.))
        .bg(t.bg1)
        .border_t_1()
        .border_color(t.border2)
        .text_size(px(TEXT_XS))
        .text_color(t.text3)
        .child(div().flex_1().min_w_0().child(status))
        .when_some(action, |row, action| {
            row.child(h_flex().gap(px(3.)).child(kbd("↑", cx)).child(kbd("↓", cx)))
                .child("Navigate")
                .child(kbd("↩", cx).ml(px(10.)))
                .child(
                    div()
                        .text_size(px(TEXT_S))
                        .text_color(t.text2)
                        .child(action),
                )
        })
}

pub(super) fn show_picker(panel: Stateful<Div>, window: &Window, cx: &App) -> Div {
    backdrop(0.58, cx)
        .items_start()
        .pt(window.viewport_size().height * 0.11)
        .child(panel)
}
