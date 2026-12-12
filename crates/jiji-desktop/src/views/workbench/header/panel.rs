//! What every tray is built from: the recessed panel under the header,
//! its title, consequences and confirm row, and the destination list the
//! rebase, compare and move-into trays share.

use std::ops::Range;
use std::rc::Rc;

use gpui::{
    div, prelude::*, px, uniform_list, AnyElement, App, ClickEvent, Context, Div, FontWeight,
    Stateful, Window,
};
use jiji_core::snapshot::{GraphNode, NodeKind, RepoSnapshot};

use super::{kind_glyph, title_or_none, Tray};
use crate::logic::inspect::{find_node, CompareMode};
use crate::logic::picker::{chosen, row_labels, toggle_mark};
use crate::logic::text::short_id;
use crate::shell::Dismiss;
use crate::theme::{theme, Theme, RADIUS_M, RADIUS_S, TEXT_M, TEXT_S, TEXT_XS};
use crate::ui::vertical_only;
use crate::ui::{
    btn, h_flex, input::field, keyboard_on, label_box, rich, ring, tooltip, truncated,
    trunk_label, v_flex, NodeExt as _, Tabular as _,
};
use crate::views::workbench::{
    TrayConfirm, TrayDown, TrayEnter, TrayMark, TrayUp, WorkbenchView,
};

/// A list row shows this many names; the rest are counted, and named on
/// hover.
const ROW_LABELS: usize = 3;
const ROW_H: f32 = 26.;
/// How tall a destination list grows before it scrolls.
pub(super) const LIST_MAX_H: f32 = 200.;

/// How one row of a destination list stands this frame.
pub(super) struct DestRow {
    pub(super) key: usize,
    /// It is the choice, or part of it: the current row of a plain list,
    /// a marked row of one that takes several.
    pub(super) chosen: bool,
    /// Where the list's keys are, while that is not also the choice.
    pub(super) cursor: bool,
    /// The keyboard holds the list, on this row.
    pub(super) ringed: bool,
    /// Its place among the parents being picked (2, 3, …), in a list
    /// that takes several; `None` for a row that is not chosen.
    pub(super) place: Option<usize>,
    /// The list takes several picks: every row keeps a seat for a place.
    pub(super) multi: bool,
}

impl WorkbenchView {
    /// The tray's panel: a dialog named `name` (an alert dialog when it
    /// asks before rewriting), tinted when what it asks for is destructive.
    /// It takes the keys of a tray that has no field or list to give them
    /// to, and is no stop on Tab's path itself: a destination list in it
    /// is one, after its filter.
    pub(super) fn tray(
        &self,
        danger: bool,
        name: impl Into<gpui::SharedString>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let t = theme(cx);
        div()
            .id("tray")
            .role(if matches!(self.header.tray, Tray::Confirm(_)) {
                gpui::Role::AlertDialog
            } else {
                gpui::Role::Dialog
            })
            .aria_label(name)
            .key_context("Tray")
            .track_focus(&self.header.tray_focus)
            .flex()
            .flex_col()
            .px(px(16.))
            .py(px(12.))
            .border_t_1()
            .border_color(t.border2)
            .bg(if danger {
                Theme::blend(t.danger, 0.06, t.bg_well)
            } else {
                t.bg_well
            })
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.close_tray(window, cx)))
            .on_action(
                cx.listener(|this, _: &TrayConfirm, window, cx| this.tray_submit(true, window, cx)),
            )
            // Return on a control inside the tray presses that control.
            .on_action(cx.listener(|this, _: &TrayEnter, window, cx| {
                let header = &this.header;
                if header.tray_focus.is_focused(window) || header.list_focus.is_focused(window) {
                    this.tray_submit(false, window, cx);
                } else {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &TrayUp, _, cx| this.move_dest(-1, cx)))
            .on_action(cx.listener(|this, _: &TrayDown, _, cx| this.move_dest(1, cx)))
            .on_action(cx.listener(|this, _: &TrayMark, _, cx| this.mark_current(cx)))
    }

    /// A tray's opening line: the verb and its subject in full ink, then
    /// quiet context.
    pub(super) fn tray_title(&self, lead: &str, context: String, cx: &App) -> Div {
        let t = theme(cx);
        h_flex()
            .min_w_0()
            .gap(px(8.))
            .items_baseline()
            .text_size(px(TEXT_M))
            .font_weight(FontWeight::SEMIBOLD)
            .child(div().flex_shrink_0().child(rich(lead, cx)))
            .child(
                div()
                    .min_w_0()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(t.text3)
                    .child(truncated(context)),
            )
    }

    pub(super) fn label(&self, text: &'static str, cx: &App) -> Div {
        div()
            .mt(px(10.))
            .mb(px(4.))
            .text_size(px(TEXT_XS))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(theme(cx).text3)
            .child(text)
    }

    /// What will happen, one consequence per line.
    pub(super) fn consequences(&self, items: Vec<(String, bool)>, cx: &App) -> Div {
        let t = theme(cx);
        let mut list = v_flex()
            .mt(px(8.))
            .gap(px(2.))
            .text_size(px(TEXT_S))
            .line_height(gpui::relative(1.5));
        for (text, blocked) in items {
            list = list.child(
                h_flex()
                    .items_start()
                    .gap(px(6.))
                    .text_color(if blocked { t.warn } else { t.text2 })
                    .child(div().flex_shrink_0().child("•"))
                    .child(div().flex_1().min_w_0().child(rich(&text, cx))),
            );
        }
        list
    }

    /// A tray's closing row: a hint, the error if one, then the buttons.
    pub(super) fn confirm_row(&self, hint: String, buttons: Vec<AnyElement>, cx: &App) -> Div {
        let t = theme(cx);
        let mut row = h_flex().mt(px(12.)).gap(px(8.)).child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(px(TEXT_XS))
                .text_color(t.text3)
                .child(hint),
        );
        if let Some(error) = &self.header.error {
            row = row.child(
                div()
                    .id("tray-error")
                    .alert(error.clone())
                    .min_w_0()
                    .max_w(px(360.))
                    .text_size(px(TEXT_XS))
                    .text_color(t.danger)
                    .tooltip(tooltip(error.clone()))
                    .child(truncated(
                        error.lines().next().unwrap_or_default().to_owned(),
                    )),
            );
        }
        row.children(buttons)
    }

    pub(super) fn cancel_button(&self, label: &'static str, cx: &mut Context<Self>) -> AnyElement {
        btn("tray-cancel", label)
            .disabled(self.header.acting)
            .on_click(cx.listener(|this, _, window, cx| this.close_tray(window, cx)))
            .into_any_element()
    }

    /// One row of a destination list: marker, short id, title, and the
    /// names on it. The chosen row is filled; `ringed` while the keyboard
    /// holds the list there. In a list that takes several picks a chosen
    /// row leads with its place among the parents.
    pub(super) fn dest_row(
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        state: DestRow,
        theme: &Theme,
        cx: &App,
    ) -> Stateful<Div> {
        let glyph_color = match node.kind {
            NodeKind::WorkingCopy => theme.working_copy,
            NodeKind::Mutable => theme.text2,
            NodeKind::Immutable => theme.text3,
        };
        let mut labels = row_labels(snapshot, node);
        // What a reader is told: the title, the id, every name on the
        // row (two rows can share a title, and a name tells them apart),
        // then its place when it has one.
        let mut name = format!(
            "{}, {}",
            title_or_none(&node.description),
            short_id(&node.id, 8)
        );
        for label in &labels {
            name.push_str(&format!(", {}", label.text));
        }
        if let Some(place) = state.place {
            name.push_str(&format!(", parent {place}"));
        }
        let mut row = h_flex()
            .id(("dest", state.key))
            .role(gpui::Role::ListBoxOption)
            .aria_label(name)
            .aria_selected(state.chosen)
            .when(state.ringed, |row| row.shadow(ring(theme.accent)))
            .w_full()
            .h(px(ROW_H))
            .gap(px(8.))
            .px(px(8.))
            .rounded(px(RADIUS_S))
            .text_size(px(TEXT_S))
            .cursor_pointer();
        if state.multi {
            row = row.child(
                h_flex()
                    .w(px(10.))
                    .flex_shrink_0()
                    .justify_center()
                    .tabular()
                    .font_family(theme.mono.clone())
                    .text_size(px(TEXT_XS))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(theme.accent_strong)
                    .children(state.place.map(|place| place.to_string())),
            );
        }
        row = row
            .child(
                div()
                    .w(px(12.))
                    .flex_shrink_0()
                    .font_family(theme.mono.clone())
                    .text_color(glyph_color)
                    .child(kind_glyph(node.kind)),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .font_family(theme.mono.clone())
                    .text_color(theme.text3)
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(theme.text1)
                            .child(short_id(&node.id, 2).to_owned()),
                    )
                    .child(node.id.chars().skip(2).take(2).collect::<String>()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_color(theme.text2)
                    .child(truncated(title_or_none(&node.description).to_owned())),
            );
        let more: Vec<String> = labels
            .split_off(labels.len().min(ROW_LABELS))
            .into_iter()
            .map(|label| label.text)
            .collect();
        for label in labels {
            let selector = format!("dest-label-{}-{}", node.id, label.text);
            row = row.child(
                if label.trunk {
                    trunk_label(label.text, cx)
                } else if label.remote {
                    // A position on a remote, not a bookmark here: quiet,
                    // as the graph draws it.
                    label_box(theme.text3, theme.border2)
                        .font_family(theme.mono.clone())
                        .child(truncated(label.text))
                } else {
                    label_box(theme.text2, theme.border1)
                        .font_family(theme.mono.clone())
                        .child(truncated(label.text))
                }
                .max_w(px(140.))
                .debug_selector(move || selector),
            );
        }
        if !more.is_empty() {
            row = row.child(
                div()
                    .id(("dest-more", state.key))
                    .flex_shrink_0()
                    .font_family(theme.mono.clone())
                    .text_size(px(TEXT_XS))
                    .text_color(theme.text3)
                    .tooltip(tooltip(more.join(", ")))
                    .child(format!("+{}", more.len())),
            );
        }
        if state.chosen {
            row.bg(theme.accent_dim)
        } else if state.cursor {
            row.bg(theme.bg_hover)
        } else {
            let hover = theme.bg_hover;
            row.hover(move |style| style.bg(hover))
        }
    }

    /// The scrolling destination list of the open tray, named `name`: a
    /// list box, and one stop on Tab's path whose arrows travel its rows.
    /// One that takes several picks says so, and Space marks its current
    /// row. It grows to `max_height` before it scrolls.
    pub(super) fn dest_list(
        &mut self,
        name: &'static str,
        empty: &'static str,
        max_height: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let ids = Rc::new(self.visible_dests(cx));
        let focused = self.header.list_focus.is_focused(window);
        let ringed = keyboard_on(&self.header.list_focus, window);
        let multi = self.header.multi;
        let compare = self.header.tray == Tray::Compare;
        // The comparison on screen, until the keys pick another.
        let current = self.header.dest.clone().or_else(|| match &self.compare {
            CompareMode::Change(id) if compare => Some(id.clone()),
            _ => None,
        });
        // With the keys on the list and no row for the ring to ride, the
        // frame says where they are.
        let lost = ringed
            && !current
                .as_ref()
                .is_some_and(|current| ids.contains(current));
        let frame = div()
            .id("dest-frame")
            .role(gpui::Role::ListBox)
            .aria_label(name)
            .when(multi, |frame| {
                frame.a11y(|node| node.set_multiselectable())
            })
            .key_context("DestList")
            .track_focus(&self.header.list_focus)
            .mt(px(2.))
            .p(px(2.))
            .rounded(px(RADIUS_M))
            .border_1()
            .border_color(if lost { t.accent } else { t.border2 })
            .bg(t.bg1);
        if ids.is_empty() {
            return frame
                .child(
                    div()
                        .px(px(8.))
                        .py(px(6.))
                        .text_size(px(TEXT_S))
                        .text_color(t.text3)
                        .child(empty),
                )
                .into_any_element();
        }
        let height = (ids.len() as f32 * ROW_H).min(max_height);
        let list = vertical_only(uniform_list(
            "dest-list",
            ids.len(),
            cx.processor({
                let ids = ids.clone();
                move |this, range: Range<usize>, _, cx| {
                    let t = theme(cx);
                    let marks = &this.header.parents;
                    let picked = chosen(current.as_deref(), marks);
                    let mut rows = Vec::with_capacity(range.len());
                    for ix in range {
                        let id = ids[ix].clone();
                        let Some(node) = find_node(&this.snapshot, &id) else {
                            rows.push(div().h(px(ROW_H)).into_any_element());
                            continue;
                        };
                        let is_current = current.as_deref() == Some(id.as_str());
                        // A merge's first parent is not in the list: the
                        // first row chosen there is the second.
                        let first = if this.header.tray == Tray::Merge { 2 } else { 1 };
                        let place = picked.iter().position(|pick| *pick == id);
                        let hover_id = id.clone();
                        let selector = format!("dest-row-{id}");
                        let row = Self::dest_row(
                            &this.snapshot,
                            node,
                            DestRow {
                                key: ix,
                                chosen: place.is_some(),
                                cursor: is_current && place.is_none(),
                                ringed: ringed && is_current,
                                place: place.filter(|_| multi).map(|at| at + first),
                                multi,
                            },
                            &t,
                            cx,
                        )
                        .when(focused && is_current, |row| row.aria_active_descendant())
                        .debug_selector(move || selector)
                        .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                            if compare {
                                this.set_compare(CompareMode::Change(id.clone()), cx);
                                this.close_tray(window, cx);
                                return;
                            }
                            // ⌘-click marks or unmarks, where rows can be
                            // marked; a plain click chooses this row alone.
                            let header = &mut this.header;
                            if header.multi && event.modifiers().platform {
                                toggle_mark(header.dest.as_deref(), &mut header.parents, &id);
                            } else {
                                header.parents.clear();
                            }
                            header.dest = Some(id.clone());
                            this.picked_by_hand(cx);
                            cx.notify();
                        }))
                        .on_hover(cx.listener(
                            move |this, hovered: &bool, _, cx| {
                                let next = hovered.then(|| hover_id.clone());
                                if (*hovered || this.header.dest_hover.as_ref() == Some(&hover_id))
                                    && this.header.dest_hover != next
                                {
                                    this.header.dest_hover = next;
                                    cx.notify();
                                }
                            },
                        ));
                        rows.push(row.into_any_element());
                    }
                    rows
                }
            }),
        ))
        .track_scroll(&self.header.dest_scroll)
        .h(px(height));
        frame.child(list).into_any_element()
    }

    pub(super) fn dest_filter(&self, window: &Window, cx: &App) -> Option<Div> {
        (self.dest_candidates().len() > 6).then(|| {
            field(&self.header.filter, window, cx)
                .w(px(260.))
                .font_family(theme(cx).mono.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use gpui::accesskit::Node;
    use gpui::{Element, Role, TestAppContext, VisualTestContext};
    use jiji_core::snapshot::RepoSnapshot;

    use super::DestRow;
    use crate::app::UiIntent;
    use crate::logic::inspect::{find_node, CompareMode};
    use crate::views::workbench::header::testing::{
        click_row, current, done, picks, planted, retype, send, workbench,
    };
    use crate::views::workbench::header::Tray;
    use crate::views::workbench::WorkbenchView;

    const WC: &str = "ktpqsmxw";

    #[gpui::test]
    fn typing_in_the_filter_makes_its_top_match_the_current_row(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("filter-top-match", WC, |_| {}, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Rebase, cx);
        // Rebase opens with nothing picked, the keys in its filter.
        assert_eq!(picks(&view, cx), (None, vec![], Tray::Rebase));

        // ↓ from the filter takes the first row. Typing then finds two
        // others, and the first of them is current: not the row that was.
        crate::testing::press(window.into(), "down", cx);
        let first = current(&view, cx).expect("the first row is current");
        retype(window, "palette", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("toznkvpq"));
        assert_ne!(first, "toznkvpq");
        // The arrows travel what the filter left, and more typing starts
        // from its top again.
        crate::testing::press(window.into(), "down", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("swkmlnxu"));
        retype(window, "palette m", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("swkmlnxu"));

        // Return acts on the row the typing found.
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(
            done(&model, cx).as_deref(),
            Some("Rebased ktpqsmxw onto swkmlnxu")
        );
        assert_eq!(picks(&view, cx).2, Tray::None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_filter_that_finds_nothing_leaves_nothing_to_confirm(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("filter-no-match", WC, |_| {}, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Rebase, cx);
        crate::testing::press(window.into(), "down", cx);
        assert!(current(&view, cx).is_some());

        // The row that was current is hidden with every other: Return has
        // nothing to act on, and nothing is rebased onto a row out of
        // sight.
        retype(window, "no such change", cx);
        assert_eq!(current(&view, cx), None);
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(done(&model, cx), None);
        assert_eq!(picks(&view, cx).2, Tray::Rebase);

        // Cleared, the list is whole again and its top row is current.
        cx.simulate_keystrokes(window.into(), "cmd-a backspace");
        cx.run_until_parked();
        let top = view.read_with(cx, |view, cx| view.visible_dests(cx)[0].clone());
        assert_eq!(current(&view, cx), Some(top));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_current_row_out_of_sight_is_not_acted_on_however_it_got_there(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("filter-hidden-row", WC, |_| {}, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Rebase, cx);
        crate::testing::press(window.into(), "down", cx);
        let picked = current(&view, cx).expect("the first row is current");
        // The filter comes to hold text that hides the row without a key
        // being typed: nothing has moved the current row off it.
        view.update(cx, |view, cx| {
            view.header
                .filter
                .update(cx, |input, cx| input.set_text("palette", cx));
            cx.notify();
        });
        cx.run_until_parked();
        assert_eq!(current(&view, cx), Some(picked));
        view.read_with(cx, |view, cx| assert_eq!(view.current_dest(cx), None));
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(done(&model, cx), None);
        assert_eq!(picks(&view, cx).2, Tray::Rebase);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn compare_and_move_into_act_on_the_filters_top_match_too(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("filter-other-trays", WC, |_| {}, cx);
        let view = workbench(window, cx);

        // Compare against any change: Return compares with the match.
        send(&model, UiIntent::Compare(None), cx);
        retype(window, "sticky", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("nzpwlxvr"));
        crate::testing::press(window.into(), "enter", cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.compare, CompareMode::Change("nzpwlxvr".into()));
            assert_eq!(view.header.tray, Tray::None);
        });

        // Split's move-into: the checked file moves into the match.
        let path = "src/lib/styles/tokens.css";
        send(
            &model,
            UiIntent::Split {
                into: true,
                pick: Some(crate::logic::split::Preselect {
                    commit_id: view
                        .read_with(cx, |v, _| v.header_node().unwrap().commit_id.clone()),
                    path: path.into(),
                    part: crate::logic::split::Part::File,
                }),
            },
            cx,
        );
        retype(window, "sticky", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("nzpwlxvr"));
        crate::testing::press(window.into(), "enter", cx);
        let moved = done(&model, cx).expect("the move ran");
        assert!(moved.ends_with("into nzpwlxvr"), "{moved}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_filter_finds_a_row_by_a_remote_name_and_the_row_wears_it(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("filter-remote-names", "toznkvpq", |_| {}, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Rebase, cx);

        // Trunk's row reads `main`, the local bookmark on it; the remote's
        // name finds it all the same.
        retype(window, "main@origin", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("uvkmrtpz"));
        // A branch that is only on the remote finds its commit too, and
        // is on the row by its qualified name.
        retype(window, "graph-spike", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("uvkmrtpz"));
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        for label in ["main", "graph-spike@origin"] {
            assert!(
                cx.debug_bounds(Box::leak(format!("dest-label-uvkmrtpz-{label}").into_boxed_str()))
                    .is_some(),
                "trunk's row wears {label}"
            );
        }
        // The remote's `main` is the local one here: said once.
        assert!(cx.debug_bounds("dest-label-uvkmrtpz-main@origin").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn rebase_takes_several_destinations_and_opens_on_a_merge_s_parents(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("rebase-several", WC, |_| {}, cx);
        let view = workbench(window, cx);
        let (parent, other) = ("lwnouzpy", "qvlxnsry");
        let parents = |cx: &mut VisualTestContext| {
            let snapshot = model.read_with(cx, |model, _| model.snapshot().unwrap().clone());
            find_node(&snapshot, WC).unwrap().parents.clone()
        };
        send(&model, UiIntent::Rebase, cx);
        let mut cx = VisualTestContext::from_window(window.into(), cx);

        // The parent the change is on is listed. Alone it is no rebase,
        // and Return does nothing.
        click_row(parent, false, &mut cx);
        crate::testing::press(window.into(), "enter", &mut cx);
        assert_eq!(picks(&view, &mut cx), (Some(parent.into()), vec![], Tray::Rebase));
        // ⌘-click adds a destination and keeps the first: the graph marks
        // both, and the change becomes a merge of them in that order.
        click_row(other, true, &mut cx);
        let preview = view.read_with(&cx, |view, _| view.rewrite_preview().unwrap());
        assert_eq!(preview.1, [parent, other]);
        crate::testing::press(window.into(), "enter", &mut cx);
        assert_eq!(
            done(&model, &mut cx).as_deref(),
            Some("Rebased ktpqsmxw onto lwnouzpy and qvlxnsry")
        );
        assert_eq!(parents(&mut cx), [parent, other]);

        // On a merge the tray opens with its parents marked, in order: as
        // they stand there is nothing to rebase.
        send(&model, UiIntent::Rebase, &mut cx);
        let marked = vec![parent.to_owned(), other.to_owned()];
        assert_eq!(picks(&view, &mut cx), (None, marked, Tray::Rebase));
        crate::testing::press(window.into(), "enter", &mut cx);
        assert_eq!(picks(&view, &mut cx).2, Tray::Rebase);
        // Unmarked and marked again, the first parent is the second.
        click_row(parent, true, &mut cx);
        click_row(parent, true, &mut cx);
        crate::testing::press(window.into(), "enter", &mut cx);
        assert_eq!(parents(&mut cx), [other, parent]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The mock repository cut down to one stack on trunk: a list short
    /// enough to have no filter.
    fn one_stack(snapshot: &mut RepoSnapshot) {
        let kept = [WC, "lwnouzpy", "mvkortsq", "nzpwlxvr", "uvkmrtpz"];
        snapshot.nodes.retain(|node| kept.contains(&node.id.as_str()));
        snapshot.bookmarks.retain(|b| kept.contains(&b.target.as_str()));
        snapshot.workstreams.truncate(1);
        snapshot.conflicts.clear();
    }

    #[gpui::test]
    fn the_list_is_a_stop_of_its_own_after_the_filter(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("list-stop", WC, |_| {}, cx);
        let view = workbench(window, cx);
        let focused = |cx: &mut TestAppContext| {
            window.update(cx, |_, window, cx| window.focused(cx)).unwrap()
        };
        let list = view.read_with(cx, |view, _| view.header.list_focus.clone());
        send(&model, UiIntent::Rebase, cx);
        let filter = focused(cx).expect("the filter has the keys");
        assert_ne!(filter, list);

        // Tab from the filter reaches the list, Shift-Tab goes back.
        crate::testing::press(window.into(), "tab", cx);
        assert_eq!(focused(cx), Some(list.clone()));
        crate::testing::press(window.into(), "shift-tab", cx);
        assert_eq!(focused(cx), Some(filter));

        // On the list, the arrows travel it and Return confirms.
        crate::testing::press(window.into(), "tab down down", cx);
        let picked = current(&view, cx).expect("the second row is current");
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(
            done(&model, cx),
            Some(format!("Rebased ktpqsmxw onto {picked}"))
        );
        let _ = std::fs::remove_dir_all(dir);

        // A list too short for a filter takes the keys itself as the tray
        // opens.
        let (dir, model, window) = planted("list-stop-short", WC, one_stack, cx);
        let view = workbench(window, cx);
        let list = view.read_with(cx, |view, _| view.header.list_focus.clone());
        send(&model, UiIntent::Rebase, cx);
        let on = window.update(cx, |_, window, cx| window.focused(cx)).unwrap();
        assert_eq!(on, Some(list));
        // The first row is the parent the change is on already.
        crate::testing::press(window.into(), "down down enter", cx);
        assert_eq!(
            done(&model, cx).as_deref(),
            Some("Rebased ktpqsmxw onto mvkortsq")
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_mark_whose_change_is_gone_from_a_new_snapshot_is_dropped(cx: &mut TestAppContext) {
        let (dir, model, window) = planted("list-marks-gone", WC, |_| {}, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Rebase, cx);
        view.update(cx, |view, cx| {
            view.header.dest = Some("swkmlnxu".into());
            view.header.parents = vec!["toznkvpq".into(), "swkmlnxu".into(), "uvkmrtpz".into()];
            cx.notify();
        });
        // The palette stack is abandoned somewhere else, and a refresh
        // brings the news.
        let mut next = model.read_with(cx, |model, _| (**model.snapshot().unwrap()).clone());
        next.nodes
            .retain(|node| !["toznkvpq", "swkmlnxu"].contains(&node.id.as_str()));
        model.update(cx, |model, cx| {
            model.apply_snapshot(std::sync::Arc::new(next), cx)
        });
        cx.run_until_parked();
        assert_eq!(
            picks(&view, cx),
            (None, vec!["uvkmrtpz".to_owned()], Tray::Rebase)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_row_is_told_with_its_names_and_its_place_when_it_is_chosen(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("list-row-node");
        crate::testing::install(&dir, cx);
        let window = cx.add_empty_window();
        window.update(|_, cx| {
            let snapshot = jiji_core::mock::mock_snapshot(Path::new("/repo"));
            let theme = crate::theme::theme(cx);
            let told = |id: &str, place: Option<usize>, cx: &gpui::App| {
                let state = DestRow {
                    key: 0,
                    chosen: place.is_some(),
                    cursor: place.is_none(),
                    ringed: false,
                    place,
                    multi: true,
                };
                let node = find_node(&snapshot, id).unwrap();
                let row = WorkbenchView::dest_row(&snapshot, node, state, &theme, cx);
                assert_eq!(row.a11y_role(), Some(Role::ListBoxOption));
                let mut told = Node::new(Role::ListBoxOption);
                row.write_a11y_info(&mut told);
                (told.label().map(str::to_owned), told.is_selected())
            };
            // A chosen row is a selected option, named with its place.
            let (label, selected) = told("toznkvpq", Some(3), cx);
            assert_eq!(
                label.as_deref(),
                Some("feat: fuzzy revset filters in the palette, toznkvpq, parent 3")
            );
            assert_eq!(selected, Some(true));
            // One that is only where the keys are is not selected. Its
            // names are told with it, the remote's as the row shows it.
            let (label, selected) = told("uvkmrtpz", None, cx);
            assert_eq!(
                label.as_deref(),
                Some("release: cut 0.41 changelog, uvkmrtpz, main, graph-spike@origin")
            );
            assert_eq!(selected, Some(false));
        });
        let _ = std::fs::remove_dir_all(dir);
    }
}
