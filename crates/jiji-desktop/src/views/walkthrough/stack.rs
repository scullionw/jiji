//! Read-only stack, newest first as in Publish. Each row selects the
//! captured patch, including the landed commit after a squash.
use gpui::{div, prelude::*, px, Context, Div, Role, Stateful};
use jiji_cli::{DemoChange, DemoReport, DemoState};

use super::Walkthrough;
use crate::logic::text::short_id;
use crate::theme::{theme, TEXT_M, TEXT_S};
use crate::ui::{
    a11y::spoken, btn, h_flex, lead_bar_in, node_mark, tag, truncated, trunk_label, v_flex, Mark,
    Tabbable,
};

impl Walkthrough {
    pub(super) fn stack(
        &self,
        report: &DemoReport,
        width: f32,
        height: f32,
        cx: &Context<Self>,
    ) -> Div {
        let t = theme(cx);
        let changes = &report.steps[self.step].changes;
        let selected = self
            .selected
            .map_or("Original mixed change", |i| changes[i].title.as_str());
        let narrow = width < 610.;
        let main = changes.iter().rposition(|c| c.state == DemoState::Landed);
        let rail = v_flex()
            .flex_shrink_0()
            .bg(t.bg2)
            .border_color(t.border2)
            .map(|col| {
                if narrow {
                    col.w_full().border_b_1()
                } else {
                    col.w(px(248.)).h_full().border_r_1()
                }
            })
            .child(self.change(&changes[1], 1, main == Some(1), cx))
            .child(self.change(&changes[0], 0, main == Some(0), cx))
            .child(
                h_flex()
                    .relative()
                    .flex_shrink_0()
                    .h(px(42.))
                    .pl(px(12.))
                    .gap(px(10.))
                    .child(
                        div()
                            .absolute()
                            .top_0()
                            .left(px(17.))
                            .h(px(15.))
                            .w(px(3.))
                            .bg(t.text3),
                    )
                    .child(node_mark(Mark::Base, t.text3, 13.))
                    .child(if main.is_none() {
                        trunk_label("main", cx)
                    } else {
                        div()
                            .text_size(px(TEXT_S))
                            .text_color(t.text2)
                            .child("Original base")
                    })
                    .child(
                        div()
                            .font_family(t.mono.clone())
                            .text_size(px(TEXT_S))
                            .text_color(t.text2)
                            .child(short_id(&report.commits[0], 10).to_owned()),
                    ),
            )
            .when(self.step == 0, |rail| {
                rail.child(
                    h_flex().flex_shrink_0().px(px(12.)).py(px(4.)).child(
                        btn("walk-original", "Before split")
                            .small()
                            .selected(self.selected.is_none())
                            .tooltip("Toggle the original mixed change (O)")
                            .on_click(cx.listener(|view, _, _, cx| view.toggle_original(cx))),
                    ),
                )
            })
            .child(
                div()
                    .mt_auto()
                    .px(px(12.))
                    .py(px(8.))
                    .text_size(px(TEXT_S))
                    .text_color(t.text2)
                    .child("↑ ↓  Change     ← →  Step"),
            );
        div()
            .flex()
            .relative()
            .flex_shrink_0()
            .w_full()
            .border_1()
            .border_color(t.border2)
            .overflow_hidden()
            .map(|row| {
                if narrow {
                    row.flex_col()
                } else {
                    row.flex_row().h(px(height))
                }
            })
            .child(spoken("walk-selection", format!("Showing {selected}")))
            .child(rail)
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .bg(t.bg1)
                    .map(|pane| {
                        if narrow {
                            pane.w_full().h(px(height))
                        } else {
                            pane.flex_1().h_full()
                        }
                    })
                    .child(self.surface.clone()),
            )
    }

    fn change(
        &self,
        change: &DemoChange,
        index: usize,
        on_main: bool,
        cx: &Context<Self>,
    ) -> Stateful<Div> {
        let t = theme(cx);
        let selected = self.selected == Some(index);
        let landed = change.state == DemoState::Landed;
        let mark = if landed {
            Mark::Base
        } else {
            Mark::Station { filled: selected }
        };
        let hue = if landed { t.ok } else { t.accent };
        let (state, ink) = match change.state {
            DemoState::Local => ("Local", t.text2),
            DemoState::Failing => ("Failing", t.danger),
            DemoState::Passing => ("Passing", t.ok),
            DemoState::Landed => ("Landed", t.ok),
        };
        let status = change
            .number
            .map_or_else(|| state.to_owned(), |n| format!("#{n}  {state}"));
        let hash = short_id(&change.diff.id, 10).to_owned();
        let branch = if on_main { " · main" } else { "" };
        let below = if index == 0 { t.text3 } else { hue };
        v_flex()
            .id(("walk-change", index))
            .role(Role::Button)
            .aria_label(format!("{} · {status} · {hash}{branch}", change.title))
            .aria_selected(selected)
            .tabbable(cx)
            .relative()
            .cursor_pointer()
            .flex_shrink_0()
            .min_w_0()
            .h(px(62.))
            .pl(px(35.))
            .pr(px(8.))
            .pt(px(9.))
            .gap(px(4.))
            .when_else(
                selected,
                |row| row.bg(t.selected).child(lead_bar_in(hue)),
                |row| row.hover(|s| s.bg(t.bg_hover)),
            )
            .when(index == 0, |row| {
                row.child(
                    div()
                        .absolute()
                        .top_0()
                        .left(px(17.))
                        .h(px(13.))
                        .w(px(3.))
                        .bg(hue),
                )
            })
            .child(
                div()
                    .absolute()
                    .left(px(17.))
                    .top(px(25.))
                    .bottom_0()
                    .w(px(3.))
                    .bg(below),
            )
            .child(
                div()
                    .absolute()
                    .left(px(12.))
                    .top(px(12.))
                    .size(px(13.))
                    .child(node_mark(mark, hue, 13.)),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(TEXT_M))
                    .child(truncated(change.title.clone())),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(tag(status, ink))
                    .child(
                        div()
                            .font_family(t.mono.clone())
                            .text_size(px(TEXT_S))
                            .text_color(t.text2)
                            .child(hash),
                    )
                    .when(on_main, |row| row.child(trunk_label("main", cx))),
            )
            .on_click(cx.listener(move |view, _, _, cx| view.select(Some(index), cx)))
    }
}
