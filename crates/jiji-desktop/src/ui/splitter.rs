//! A divider between two panes: the pointer drags it, and the keyboard
//! moves it once Tab reaches it — arrows by [`STEP`], Home and End to its
//! limits. Its owner keeps the size and acts on the moves; this draws the
//! hairline, its grip, the mark of keyboard focus, and tells assistive
//! technology what it resizes and where it stands.

use gpui::{
    actions, div, prelude::*, px, App, CursorStyle, Div, FocusHandle, KeyBinding, MouseButton,
    Orientation, Role, SharedString, Stateful, Window,
};

use super::keyboard_on;
use crate::theme::theme;

actions!(splitter, [Narrower, Wider, Narrowest, Widest]);

/// One arrow press.
pub const STEP: f32 = 16.;

pub fn bind_keys(cx: &mut App) {
    let splitter = Some("Splitter");
    let rows = Some("RowSplitter");
    cx.bind_keys([
        KeyBinding::new("left", Narrower, splitter),
        KeyBinding::new("right", Wider, splitter),
        KeyBinding::new("home", Narrowest, splitter),
        KeyBinding::new("end", Widest, splitter),
        // The pane being resized is below the divider.
        KeyBinding::new("up", Wider, rows),
        KeyBinding::new("down", Narrower, rows),
        KeyBinding::new("home", Widest, rows),
        KeyBinding::new("end", Narrowest, rows),
    ]);
}

/// Where a move takes `size`, inside `min..=max`.
pub fn moved(size: f32, min: f32, max: f32, by: f32) -> f32 {
    (size + by).clamp(min, max.max(min))
}

/// The divider for a pane of this size inside `min..=max`, lit while
/// `dragging`. Its owner adds the actions that move it, and through `grip`
/// the presses that drag and reset it.
#[allow(clippy::too_many_arguments)]
pub fn splitter(
    id: &'static str,
    name: impl Into<SharedString>,
    focus: &FocusHandle,
    orientation: Orientation,
    size: f32,
    min: f32,
    max: f32,
    dragging: bool,
    window: &Window,
    cx: &App,
    grip: impl FnOnce(Stateful<Div>) -> Stateful<Div>,
) -> Stateful<Div> {
    let t = theme(cx);
    let keyed = keyboard_on(focus, window);
    let rows = orientation == Orientation::Horizontal;
    let strip = |thickness: f32| {
        let inset = px((1. - thickness) / 2.);
        if rows {
            div()
                .absolute()
                .left_0()
                .right_0()
                .top(inset)
                .h(px(thickness))
        } else {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .left(inset)
                .w(px(thickness))
        }
    };
    div()
        .id(id)
        .key_context(if rows { "RowSplitter" } else { "Splitter" })
        .track_focus(focus)
        .role(Role::Splitter)
        .aria_label(name)
        .aria_orientation(orientation)
        .aria_numeric_value(size.round() as f64)
        .aria_min_numeric_value(min.round() as f64)
        .aria_max_numeric_value(max.round() as f64)
        .aria_numeric_value_step(STEP as f64)
        .relative()
        .flex_shrink_0()
        .when(rows, |el| el.h(px(1.)).w_full())
        .when(!rows, |el| el.w(px(1.)).h_full())
        .bg(if dragging { t.accent } else { t.border2 })
        // With the keys on it, the hairline thickens into the accent's
        // two-pixel rule plus one: the divider is what the arrows move.
        .when(keyed, |el| el.child(strip(3.).bg(t.accent)))
        // The grip, wider than the hairline it holds. A press on it drags;
        // it never takes the keys, as no control's press does.
        .child(grip(
            strip(7.)
                .id("grip")
                .cursor(if rows {
                    CursorStyle::ResizeUpDown
                } else {
                    CursorStyle::ResizeLeftRight
                })
                .on_mouse_down(MouseButton::Left, |_, window, _| window.prevent_default()),
        ))
}

#[cfg(test)]
mod tests {
    use super::moved;

    #[test]
    fn a_move_stays_inside_the_limits() {
        assert_eq!(moved(400., 320., 760., 16.), 416.);
        assert_eq!(moved(330., 320., 760., -16.), 320.);
        assert_eq!(moved(400., 320., 760., f32::NEG_INFINITY), 320.);
        assert_eq!(moved(400., 320., 760., f32::INFINITY), 760.);
        // A window too narrow for the minimum holds the minimum.
        assert_eq!(moved(400., 320., 300., 16.), 320.);
    }
}
