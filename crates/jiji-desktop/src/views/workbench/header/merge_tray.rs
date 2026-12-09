//! The New Merge Change tray: the selected change and the parents picked
//! from its list become one change (`jj new A B …`), and the first
//! parent's bookmark can move onto it in the same operation.
//!
//! The list is the one Rebase picks from, taking several picks. What the
//! tray fills in for the user (the row it opens on, the description, the
//! bookmark boxes) follows the parents chosen until the user touches it.

use std::collections::HashMap;

use gpui::{div, prelude::*, px, AnyElement, App, Context, Entity, FontWeight, Window};
use jiji_core::snapshot::{BookmarkState, GraphNode, NewMergeRequest, RepoSnapshot};

use super::panel::LIST_MAX_H;
use super::{title_or_none, Tray};
use crate::logic::inspect::find_node;
use crate::logic::merge::{
    consequences, default_description, first_parent, movable_bookmarks, moves_by_default,
    parent_name, parents_line, refusal, related_parents, stood_in_note, trunk_to_merge,
};
use crate::logic::picker::{chosen, row_labels};
use crate::logic::text::short_id;
use crate::theme::{theme, RADIUS_M, TEXT_S, TEXT_XS};
use crate::ui::input::grip;
use crate::ui::{btn, checkbox, h_flex, middot, rich, NodeExt as _, Tabular as _, TextInput};
use crate::views::workbench::WorkbenchView;

/// What the tray and the header's two bars take of the pane's height
/// besides the list, with the lines the tray usually says.
const TRAY_BESIDES_LIST: f32 = 500.;

pub(in crate::views::workbench) struct MergeState {
    /// The merge's first parent. Settled when the tray opens, and the
    /// same for as long as it is open, whatever a refresh brings. It is
    /// the selected change, or the one an empty working copy stood for.
    pub(super) first: Option<String>,
    /// The user moved the current row or marked one: the row the tray
    /// opened on no longer follows trunk.
    pub(super) row_touched: bool,
    pub(super) description: Entity<TextInput>,
    /// The user typed in the description, or cleared it: it stays as it
    /// is.
    pub(super) description_touched: bool,
    /// The bookmark boxes the user set, by name: those stay as set.
    pub(super) bookmarks_set: HashMap<String, bool>,
}

impl MergeState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<WorkbenchView>) -> Self {
        Self {
            first: None,
            row_touched: false,
            description: cx.new(|cx| {
                TextInput::new(window, cx)
                    .multiline(2, 6)
                    .placeholder("No description: the merge is made undescribed")
                    .label("Description of the merge")
            }),
            description_touched: false,
            bookmarks_set: HashMap::new(),
        }
    }
}

/// What the tray says and offers for the parents as they stand: its lines,
/// its boxes, and whether the merge can be made.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct MergeModel {
    /// The other parents, in order.
    pub(super) others: Vec<String>,
    /// "1 feature-x · 2 main@origin": the line under the list.
    pub(super) parents: String,
    /// Each bookmark that can move onto the merge, and whether its box is
    /// checked.
    pub(super) boxes: Vec<(String, bool)>,
    /// What the merge does; `true` marks a line in the warning tone.
    pub(super) lines: Vec<(String, bool)>,
    /// There is another parent, and none that brings nothing.
    pub(super) ready: bool,
    /// What the title says of a first parent that is not the selected
    /// change.
    pub(super) note: Option<&'static str>,
}

impl WorkbenchView {
    /// The tray opens (`toggle_tray` has cleared what the last one left):
    /// the selected change is the first parent from here on, and trunk is
    /// the current row when that change is behind it, so that the usual
    /// merge is the tray opened and Return.
    ///
    /// One selected change is not taken at its word: an empty working
    /// copy that jj abandons on leaving it stands for its parent (see
    /// `first_parent`).
    pub(super) fn open_merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let first = self
            .header_node()
            .map(|selected| first_parent(&self.snapshot, selected).id.clone());
        let trunk = first
            .as_deref()
            .and_then(|first| trunk_to_merge(&self.snapshot, first));
        let merge = &mut self.header.merge;
        merge.first = first;
        merge.row_touched = false;
        merge.description_touched = false;
        merge.bookmarks_set.clear();
        merge
            .description
            .update(cx, |input, cx| input.set_rows(None, cx));
        self.header.multi = true;
        self.header.dest = trunk;
        self.reveal_current_dest(cx);
        self.merge_choice_changed(cx);
        self.focus_filter_or_list(window, cx);
    }

    /// Scroll the list to its current row.
    fn reveal_current_dest(&mut self, cx: &App) {
        let Some(dest) = self.header.dest.as_ref() else {
            return;
        };
        if let Some(at) = self.visible_dests(cx).iter().position(|id| id == dest) {
            self.header
                .dest_scroll
                .scroll_to_item(at, gpui::ScrollStrategy::Center);
        }
    }

    /// The other parents as they stand, in order: the marked rows, or the
    /// current row while it is in sight.
    pub(super) fn merge_others(&self, cx: &App) -> Vec<String> {
        let current = self.current_dest(cx);
        chosen(current.as_deref(), &self.header.parents)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    /// The parents chosen changed, or the names they go by: the
    /// description follows, unless the user has made it theirs.
    pub(super) fn merge_choice_changed(&mut self, cx: &mut Context<Self>) {
        if self.header.tray != Tray::Merge || self.header.merge.description_touched {
            return;
        }
        let others = self.merge_others(cx);
        let snapshot = &self.snapshot;
        let Some(first) = self
            .header
            .merge
            .first
            .as_deref()
            .and_then(|first| find_node(snapshot, first))
        else {
            return;
        };
        let others: Vec<&GraphNode> = others
            .iter()
            .filter_map(|id| find_node(snapshot, id))
            .collect();
        let text = default_description(snapshot, first, &others);
        self.header.merge.description.update(cx, |input, cx| {
            if input.text() != text {
                input.set_text(text, cx);
            }
        });
    }

    /// A new snapshot under the open tray. The first parent stays what it
    /// was; if it is gone, so is the merge that was being set up. The row
    /// the tray picked follows trunk for as long as the user has not
    /// picked another.
    pub(in crate::views::workbench) fn merge_snapshot_changed(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.header.tray != Tray::Merge {
            return;
        }
        let first = self.header.merge.first.clone();
        let Some(first) = first.filter(|first| find_node(&self.snapshot, first).is_some()) else {
            self.close_tray(window, cx);
            return;
        };
        if !self.header.merge.row_touched {
            let trunk = trunk_to_merge(&self.snapshot, &first);
            if self.header.dest != trunk {
                self.header.dest = trunk;
                self.reveal_current_dest(cx);
            }
        }
        self.merge_choice_changed(cx);
    }

    /// Each bookmark that can move onto the merge, and whether its box is
    /// checked: as the user set it, else by the rule.
    fn merge_boxes<'a>(
        &self,
        snapshot: &'a RepoSnapshot,
        first: &GraphNode,
        others: &[&GraphNode],
    ) -> Vec<(&'a BookmarkState, bool)> {
        let movable = movable_bookmarks(snapshot, &first.id);
        let by_default = moves_by_default(snapshot, &movable, others);
        movable
            .into_iter()
            .map(|bookmark| {
                let set = self.header.merge.bookmarks_set.get(&bookmark.name);
                (bookmark, set.copied().unwrap_or(by_default))
            })
            .collect()
    }

    /// The open tray's model, from the snapshot and what is chosen.
    pub(super) fn merge_model(&self, cx: &App) -> Option<MergeModel> {
        let snapshot = &self.snapshot;
        let first = find_node(snapshot, self.header.merge.first.as_deref()?)?;
        let other_ids = self.merge_others(cx);
        let others: Vec<&GraphNode> = other_ids
            .iter()
            .filter_map(|id| find_node(snapshot, id))
            .collect();
        let boxes = self.merge_boxes(snapshot, first, &others);
        let movable: Vec<&BookmarkState> = boxes.iter().map(|(bookmark, _)| *bookmark).collect();
        let moving: Vec<&BookmarkState> = boxes
            .iter()
            .filter(|(_, checked)| *checked)
            .map(|(bookmark, _)| *bookmark)
            .collect();
        let description = self.header.merge.description.read(cx);
        let described = !description.text().trim().is_empty();
        let blocked = related_parents(snapshot, first, &others, &movable).blocked;
        let note = self
            .header_node()
            .and_then(|selected| stood_in_note(snapshot, first, selected));
        Some(MergeModel {
            note,
            parents: parents_line(snapshot, first, &others),
            lines: consequences(snapshot, first, &others, &moving, &movable, described),
            ready: !others.is_empty() && !blocked,
            boxes: boxes
                .iter()
                .map(|(bookmark, checked)| (bookmark.name.clone(), *checked))
                .collect(),
            others: others.iter().map(|other| other.id.clone()).collect(),
        })
    }

    pub(super) fn submit_merge(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.header.acting {
            return;
        }
        let (Some(first), Some(model)) = (self.header.merge.first.clone(), self.merge_model(cx))
        else {
            return;
        };
        if !model.ready {
            return;
        }
        let mut parents = vec![first];
        parents.extend(model.others);
        let bookmarks: Vec<String> = model
            .boxes
            .into_iter()
            .filter(|(_, checked)| *checked)
            .map(|(name, _)| name)
            .collect();
        let description = self.header.merge.description.read(cx).text().to_owned();
        // The working copy as this tray last saw it: what it says, and
        // what it took the first parent from, was read off that commit.
        // If a file saved since has made it another, the backend makes no
        // merge and says so; its sync has kept the save, the refusal
        // comes back with a fresh snapshot, and Create can be pressed
        // again on what the tray then shows.
        let working_copy = find_node(&self.snapshot, &self.snapshot.working_copy)
            .map(|working_copy| working_copy.commit_id.clone());
        let task = self.app.update(cx, |model, cx| {
            model.mutate(cx, move |backend, path| {
                backend.new_merge_change(
                    path,
                    &NewMergeRequest {
                        parents: &parents,
                        description: &description,
                        move_bookmarks: &bookmarks,
                        working_copy: working_copy.as_deref(),
                    },
                )
            })
        });
        self.run_panel(task, window, cx);
    }

    pub(super) fn render_merge_tray(
        &mut self,
        snapshot: &RepoSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = theme(cx);
        let acting = self.header.acting;
        let first = find_node(snapshot, self.header.merge.first.as_deref()?)?;
        let MergeModel {
            others,
            parents: parents_text,
            boxes,
            lines,
            ready,
            note,
        } = self.merge_model(cx)?;
        let others: Vec<&GraphNode> = others
            .iter()
            .filter_map(|id| find_node(snapshot, id))
            .collect();

        // The first parent, by its id; then, where it is not the selected
        // change, whose parent it is (first, so that a narrow pane cuts
        // the title short and not this); then the names it goes by and
        // its title.
        let names: Vec<String> = row_labels(snapshot, first)
            .into_iter()
            .map(|label| label.text)
            .collect();
        let mut context = note.map(|note| format!("{note} · ")).unwrap_or_default();
        context.push_str(&names.join(" "));
        if !names.is_empty() {
            context.push(' ');
        }
        context.push_str(&format!(
            "\u{201c}{}\u{201d}",
            title_or_none(&first.description)
        ));
        let title = self.tray_title(
            &format!("New merge change on **{}**", short_id(&first.id, 4)),
            context,
            cx,
        );

        let filter = self.dest_filter(window, cx);
        let head = h_flex()
            .items_end()
            .gap(px(8.))
            .child(self.label("Other parents", cx).flex_1())
            .children(filter.map(|filter| filter.mb(px(4.))));
        // This tray is the tallest: in a short window its list gives up
        // rows, down to three, so that Create stays on screen.
        let room: f32 = self.bounds.get().size.height.into();
        let list_height = if room > 0. {
            (room - TRAY_BESIDES_LIST).clamp(3. * 26., LIST_MAX_H)
        } else {
            LIST_MAX_H
        };
        let list = self.dest_list(
            "Other parents",
            "No matching change",
            list_height,
            window,
            cx,
        );

        // The parents as they stand: marked rows can be out of sight
        // behind the filter, and this line always names them.
        let figure = |place: usize| {
            div()
                .tabular()
                .font_family(t.mono.clone())
                .text_size(px(TEXT_XS))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.accent_strong)
                .child(place.to_string())
        };
        let mut parents = h_flex()
            .id("merge-parents")
            .status(format!("Parents: {parents_text}"))
            .mt(px(6.))
            .flex_wrap()
            .gap_x(px(6.))
            .text_size(px(TEXT_S))
            .text_color(t.text2)
            .debug_selector(|| "merge-parents".into())
            .child(div().text_color(t.text3).child("Parents"));
        for (at, parent) in std::iter::once(first)
            .chain(others.iter().copied())
            .enumerate()
        {
            if at > 0 {
                parents = parents.child(middot(cx));
            }
            parents = parents.child(
                h_flex()
                    .gap(px(4.))
                    .child(figure(at + 1))
                    .child(
                        div()
                            .font_family(t.mono.clone())
                            .child(parent_name(snapshot, parent)),
                    ),
            );
        }

        let focused = self.header.merge.description.read(cx).is_focused(window);
        let description = div()
            .relative()
            .flex()
            .px(px(8.))
            .py(px(6.))
            .rounded(px(RADIUS_M))
            .border_1()
            .border_color(if focused { t.accent } else { t.border1 })
            .bg(t.bg1)
            .font_family(t.mono.clone())
            .text_size(px(TEXT_S))
            .line_height(px(18.))
            .when(acting, |el| el.opacity(0.6))
            .debug_selector(|| "merge-description-field".into())
            .child(self.header.merge.description.clone())
            .child(grip(
                &self.header.merge.description,
                "Resize description",
                window,
                cx,
            ));

        let mut tray = self
            .tray(false, "New merge change", cx)
            .child(title)
            .child(head)
            .child(list)
            .child(parents)
            .child(self.label("Description", cx))
            .child(description);
        for (ix, (bookmark, checked)) in boxes.iter().enumerate() {
            let (name, checked) = (bookmark.clone(), *checked);
            let selector = format!("merge-move-{name}");
            tray = tray.child(
                h_flex()
                    .mt(px(if ix == 0 { 10. } else { 4. }))
                    .gap(px(8.))
                    .text_size(px(TEXT_S))
                    .text_color(t.text2)
                    .child(
                        checkbox(
                            ("merge-move", ix),
                            format!("Move {name} to the merge"),
                            Some(checked),
                            cx,
                            cx.listener(move |this, _, _, cx| {
                                if this.header.acting {
                                    return;
                                }
                                let set = &mut this.header.merge.bookmarks_set;
                                set.insert(name.clone(), !checked);
                                cx.notify();
                            }),
                        )
                        .debug_selector(move || selector),
                    )
                    .child(rich(&format!("Move **{bookmark}** to the merge"), cx)),
            );
        }
        tray = tray.child(self.consequences(lines, cx));
        // A refusal here is to be read and answered (the bookmark moved,
        // the working copy changed: look again and press Create), so it
        // is said in full, not in what the closing row has room for.
        let refused = self.header.error.as_deref().map(refusal);
        tray = tray.children(refused.map(|text| self.refusal(text, cx)));

        let hint = if ready {
            "↵ to create"
        } else if others.is_empty() {
            "Pick the other parent — ↑↓ or click; Space or ⌘-click for several"
        } else {
            "A parent picked here brings nothing — unpick it to create the merge"
        };
        let create = btn(
            "confirm-go",
            if acting { "Creating…" } else { "Create merge" },
        )
        .primary()
        .disabled(acting || !ready)
        .on_click(cx.listener(|this, _, window, cx| this.submit_merge(window, cx)));
        let buttons = vec![
            self.cancel_button("Cancel", cx),
            div()
                .debug_selector(|| "merge-create".into())
                .child(create)
                .into_any_element(),
        ];
        Some(
            tray.child(self.closing_row(hint.into(), None, buttons, cx))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{px, Entity, Modifiers, TestAppContext, VisualTestContext, WindowHandle};
    use jiji_core::mock::{MOCK_TEAMMATE_COMMIT as THEIRS, MOCK_TRUNK_AHEAD as TRUNK};
    use jiji_core::snapshot::RepoSnapshot;

    use super::MergeModel;
    use crate::app::{AppModel, UiIntent};
    use crate::logic::inspect::find_node;
    use crate::shell::Shell;
    use crate::views::workbench::header::testing::{
        click_row, current, done, picks, planted, planted_behind, retype, scroll_list_to_end,
        send, workbench,
    };
    use crate::views::workbench::header::Tray;
    use crate::views::workbench::WorkbenchView;

    /// The top of the mock's main stack, under the bookmark
    /// `diff-virtualization`; the working copy, with edits, is on it.
    const TIP: &str = "lwnouzpy";
    /// Where the local `main` still is: trunk before the fetch.
    const OLD_TRUNK: &str = "uvkmrtpz";
    const WARNING: &str = "diff-model@origin has commits that diff-model does not. Pushing \
                           diff-model from this merge would drop them from the branch.";

    fn tray(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> MergeModel {
        view.read_with(cx, |view, cx| {
            view.merge_model(cx).expect("the merge tray is open")
        })
    }

    fn lines(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> Vec<String> {
        tray(view, cx)
            .lines
            .into_iter()
            .map(|(line, _)| line)
            .collect()
    }

    fn description(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> String {
        view.read_with(cx, |view, cx| {
            view.header.merge.description.read(cx).text().to_owned()
        })
    }

    fn snapshot(model: &Entity<AppModel>, cx: &mut TestAppContext) -> RepoSnapshot {
        model.read_with(cx, |model, _| (**model.snapshot().unwrap()).clone())
    }

    /// The merge the last mutation made: its id and its parents, as the
    /// backend's next snapshot has them.
    fn made(model: &Entity<AppModel>, cx: &mut TestAppContext) -> (String, Vec<String>) {
        let merge = model.read_with(cx, |model, _| {
            let crumb = model.ui().last_mutation.as_ref().expect("a merge was made");
            crumb.outcome.target_change.clone().unwrap()
        });
        let snapshot = snapshot(model, cx);
        let parents = find_node(&snapshot, &merge).unwrap().parents.clone();
        (merge, parents)
    }

    fn focus_description(
        window: WindowHandle<Shell>,
        view: &Entity<WorkbenchView>,
        cx: &mut TestAppContext,
    ) {
        window
            .update(cx, |_, window, cx| {
                let field = view.read(cx).header.merge.description.clone();
                field.update(cx, |input, cx| input.focus(window, cx));
            })
            .unwrap();
        cx.run_until_parked();
    }

    fn focus_filter(
        window: WindowHandle<Shell>,
        view: &Entity<WorkbenchView>,
        cx: &mut TestAppContext,
    ) {
        window
            .update(cx, |_, window, cx| {
                let field = view.read(cx).header.filter.clone();
                field.update(cx, |input, cx| input.focus(window, cx));
            })
            .unwrap();
        cx.run_until_parked();
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        let at = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("{selector} is on screen"))
            .center();
        cx.simulate_click(at, Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn the_menu_the_more_menu_and_the_palette_open_the_tray_on_the_selected_change(
        cx: &mut TestAppContext,
    ) {
        let (dir, model, window) = planted_behind("merge-ways-in", TIP, cx);
        let view = workbench(window, cx);
        let open_on = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| {
                (view.header.tray.clone(), view.header.merge.first.clone())
            })
        };
        let on_tip = (Tray::Merge, Some(TIP.to_owned()));
        let close = |cx: &mut TestAppContext| {
            cx.simulate_keystrokes(window.into(), "escape");
            cx.run_until_parked();
            assert_eq!(picks(&view, cx).2, Tray::None);
        };

        // The palette: "New merge change…", found by what it is for.
        cx.simulate_keystrokes(window.into(), "cmd-k");
        cx.simulate_input(window.into(), "update branch");
        cx.run_until_parked();
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(open_on(cx), on_tip);
        close(cx);

        // The row's right-click menu, where it sits under New Child Change.
        model.update(cx, |model, cx| {
            model.open_change_menu(TIP, gpui::point(px(200.), px(200.)), cx)
        });
        cx.run_until_parked();
        let ids: Vec<&'static str> = model.read_with(cx, |model, _| {
            let menu = model.menu.as_ref().expect("the menu is open");
            menu.sections.iter().flatten().map(|item| item.id).collect()
        });
        let at = ids.iter().position(|id| *id == "change.merge").unwrap();
        assert_eq!(ids[at - 1], "change.new");
        let keys = format!("{} enter", vec!["down"; at + 1].join(" "));
        cx.simulate_keystrokes(window.into(), &keys);
        cx.run_until_parked();
        assert_eq!(open_on(cx), on_tip);
        close(cx);

        // The header's More menu.
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        click("action-more", &mut cx);
        click("more-merge", &mut cx);
        assert_eq!(open_on(&mut cx), on_tip);
        view.read_with(&cx, |view, _| assert!(!view.header.more.is_open()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_tray_opens_on_trunk_for_a_change_behind_it_and_return_makes_the_merge(
        cx: &mut TestAppContext,
    ) {
        let (dir, model, window) = planted_behind("merge-on-trunk", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);

        // Trunk is the current row: trunk() as the remote has it, not the
        // local bookmark a commit behind. Everything is filled in.
        assert_eq!(picks(&view, cx), (Some(TRUNK.into()), vec![], Tray::Merge));
        let opened = tray(&view, cx);
        assert_eq!(opened.others, [TRUNK]);
        assert_eq!(opened.parents, "1 diff-virtualization · 2 main@origin");
        assert_eq!(opened.boxes, [("diff-virtualization".to_owned(), true)]);
        assert!(opened.ready);
        assert_eq!(
            description(&view, cx),
            "Merge branch 'main' into diff-virtualization"
        );
        let said = lines(&view, cx);
        assert_eq!(said[0], "Nothing is rewritten.");
        assert_eq!(
            said[2],
            "One operation: Undo removes the merge and puts diff-virtualization back."
        );
        // The working copy has edits and is not a parent: it is told.
        assert!(said[3].starts_with("Your working copy **ktpq** stays where it is."));
        assert_eq!(said.len(), 4);
        // The graph marks the parent picked, and washes nothing as moving.
        let preview = view.read_with(cx, |view, _| view.rewrite_preview().unwrap());
        assert_eq!(preview, (Default::default(), vec![TRUNK.to_owned()]));

        // Open the tray, press Return: the merge is made.
        crate::testing::press(window.into(), "enter", cx);
        let (merge, parents) = made(&model, cx);
        assert_eq!(parents, [TIP, TRUNK]);
        assert_eq!(
            done(&model, cx),
            Some(format!(
                "Started merge {merge} on {TIP} and {TRUNK}, moved diff-virtualization"
            ))
        );
        // The selection is on the merge, the tray is closed, and the
        // bookmark and the description are on it.
        let after = snapshot(&model, cx);
        let selected = model.read_with(cx, |model, _| model.ui().selected_node.clone());
        assert_eq!(selected.as_deref(), Some(merge.as_str()));
        assert_eq!(picks(&view, cx).2, Tray::None);
        let node = find_node(&after, &merge).unwrap();
        assert_eq!(node.description, "Merge branch 'main' into diff-virtualization");
        assert_eq!(node.bookmarks, ["diff-virtualization"]);

        // Undo takes all of it back.
        model.update(cx, |model, cx| model.undo_last_mutation(cx));
        cx.run_until_parked();
        let undone = snapshot(&model, cx);
        assert!(find_node(&undone, &merge).is_none());
        assert_eq!(
            find_node(&undone, TIP).unwrap().bookmarks,
            ["diff-virtualization"]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_tray_opens_on_no_row_for_a_change_that_has_trunk_already(cx: &mut TestAppContext) {
        // The usual mock: every stack sits on trunk.
        let (dir, model, window) = planted("merge-no-row", TIP, |_| {}, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        assert_eq!(picks(&view, cx), (None, vec![], Tray::Merge));
        let opened = tray(&view, cx);
        assert!(opened.others.is_empty() && !opened.ready);
        assert_eq!(opened.parents, "1 diff-virtualization");
        assert_eq!(description(&view, cx), "");
        // Nothing to create yet: Return does nothing.
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(done(&model, cx), None);
        assert_eq!(picks(&view, cx).2, Tray::Merge);
        view.read_with(cx, |view, _| assert_eq!(view.header.error, None));
        // The first parent is not a row of its own list.
        let rows = view.read_with(cx, |view, cx| view.visible_dests(cx));
        assert!(!rows.contains(&TIP.to_owned()));
        let _ = std::fs::remove_dir_all(dir);

        // Trunk itself as the first parent: nothing is behind itself.
        let (dir, model, window) = planted_behind("merge-no-row-trunk", TRUNK, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        assert_eq!(picks(&view, cx), (None, vec![], Tray::Merge));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_description_and_the_box_follow_the_parents_until_they_are_touched(
        cx: &mut TestAppContext,
    ) {
        let (dir, model, window) = planted_behind("merge-defaults-follow", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        let checked = |cx: &mut TestAppContext| tray(&view, cx).boxes[0].1;
        assert!(checked(cx));

        // ↑ from the filter: their commit, known by a remote branch. The
        // description names the branch; the box is for trunk alone.
        crate::testing::press(window.into(), "up", cx);
        assert_eq!(current(&view, cx).as_deref(), Some(THEIRS));
        assert_eq!(
            description(&view, cx),
            "Merge branch 'diff-model' into diff-virtualization"
        );
        assert!(!checked(cx));
        // A change with no bookmark goes by its commit id.
        crate::testing::press(window.into(), "up", cx);
        assert_eq!(current(&view, cx).as_deref(), Some("swkmlnxu"));
        assert_eq!(
            description(&view, cx),
            "Merge commit '27d4e6b0' into diff-virtualization"
        );
        // Back on trunk, both are as the tray opened.
        crate::testing::press(window.into(), "down down", cx);
        assert_eq!(current(&view, cx).as_deref(), Some(TRUNK));
        assert_eq!(
            description(&view, cx),
            "Merge branch 'main' into diff-virtualization"
        );
        assert!(checked(cx));

        // The user unchecks the box and writes their own description.
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        click("merge-move-diff-virtualization", &mut vcx);
        assert!(!checked(&mut vcx));
        focus_description(window, &view, &mut vcx);
        retype(window, "Bring trunk in", &mut vcx);
        // Other parents come and go; both stay as the user left them.
        click_row(THEIRS, false, &mut vcx);
        assert_eq!(description(&view, &mut vcx), "Bring trunk in");
        click_row(TRUNK, false, &mut vcx);
        assert_eq!(description(&view, &mut vcx), "Bring trunk in");
        assert!(!checked(&mut vcx), "trunk alone again, and still as the user set it");

        // Cleared is a choice too: it stays empty, and the tray says what
        // that means.
        focus_description(window, &view, &mut vcx);
        vcx.simulate_keystrokes("cmd-a backspace");
        vcx.run_until_parked();
        click_row(THEIRS, false, &mut vcx);
        assert_eq!(description(&view, &mut vcx), "");
        let said = lines(&view, &mut vcx);
        assert_eq!(
            said.last().map(String::as_str),
            Some("An undescribed change cannot be pushed.")
        );
        drop(model);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn marked_rows_are_the_parents_in_the_order_they_were_marked(cx: &mut TestAppContext) {
        let (dir, model, window) = planted_behind("merge-marks", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let marks = |cx: &mut VisualTestContext| picks(&view, cx).1;
        let other = "toznkvpq";

        // The tray opened on trunk. ⌘-click on another row keeps trunk:
        // the choice grows, it does not move.
        click_row(other, true, &mut cx);
        assert_eq!(marks(&mut cx), [TRUNK, other]);
        let two = tray(&view, &mut cx);
        assert_eq!(two.others, [TRUNK, other]);
        assert_eq!(two.parents, "1 diff-virtualization · 2 main@origin · 3 tozn");
        // Three parents: the description names both, the box is no
        // longer for trunk alone, and a conflict may have three sides.
        assert_eq!(
            description(&view, &mut cx),
            "Merge branch 'main', commit 'f31c09ab' into diff-virtualization"
        );
        assert_eq!(two.boxes, [("diff-virtualization".to_owned(), false)]);
        assert!(lines(&view, &mut cx)
            .iter()
            .any(|line| line.starts_with("A file can end up with more than two sides")));
        // The graph marks every parent chosen.
        let preview = view.read_with(&cx, |view, _| view.rewrite_preview().unwrap());
        assert_eq!(preview.1, [TRUNK, other]);

        // Typing in the filter makes its top match current and leaves the
        // marks, though both are out of sight now; the line under the
        // list still names them.
        focus_filter(window, &view, &mut cx);
        cx.simulate_input("sticky headers under");
        cx.run_until_parked();
        assert_eq!(current(&view, &mut cx).as_deref(), Some(THEIRS));
        assert_eq!(marks(&mut cx), [TRUNK, other]);
        assert_eq!(
            tray(&view, &mut cx).parents,
            "1 diff-virtualization · 2 main@origin · 3 tozn"
        );
        // Tab from the filter reaches the list, and Space marks the row
        // the keys are on.
        crate::testing::press(window.into(), "tab space", &mut cx);
        assert_eq!(marks(&mut cx), [TRUNK, other, THEIRS]);

        // A plain click chooses one row alone, as in any list.
        focus_filter(window, &view, &mut cx);
        cx.simulate_keystrokes("cmd-a backspace");
        cx.run_until_parked();
        scroll_list_to_end(&view, &mut cx);
        click_row(TRUNK, false, &mut cx);
        assert_eq!(picks(&view, &mut cx), (Some(TRUNK.into()), vec![], Tray::Merge));
        assert_eq!(tray(&view, &mut cx).others, [TRUNK]);

        // Marked again in another order: mark order is parent order,
        // whatever the list's own. Space unmarks as it marks.
        click_row(THEIRS, true, &mut cx);
        click_row(other, true, &mut cx);
        assert_eq!(marks(&mut cx), [TRUNK, THEIRS, other]);
        let list = view.read_with(&cx, |view, _| view.header.list_focus.clone());
        cx.update(|window, cx| window.focus(&list, cx));
        crate::testing::press(window.into(), "space", &mut cx);
        assert_eq!(marks(&mut cx), [TRUNK, THEIRS]);
        crate::testing::press(window.into(), "space", &mut cx);
        assert_eq!(marks(&mut cx), [TRUNK, THEIRS, other]);
        assert_eq!(
            tray(&view, &mut cx).parents,
            "1 diff-virtualization · 2 main@origin · 3 diff-model@origin · 4 tozn"
        );

        // Create sends them in that order.
        crate::testing::press(window.into(), "enter", &mut cx);
        let (merge, parents) = made(&model, &mut cx);
        assert_eq!(parents, [TIP, TRUNK, THEIRS, other]);
        assert_eq!(
            done(&model, &mut cx),
            Some(format!(
                "Started merge {merge} on {TIP}, {TRUNK}, {THEIRS} and {other}"
            ))
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_stale_local_trunk_and_the_remotes_are_two_rows_told_apart(cx: &mut TestAppContext) {
        let (dir, model, window) = planted_behind("merge-stale-trunk", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        let rows = |cx: &mut TestAppContext| view.read_with(cx, |view, cx| view.visible_dests(cx));
        assert!(rows(cx).len() > 6, "long enough to have a filter");

        // Both rows are in the list, each under its own name.
        {
            let mut cx = VisualTestContext::from_window(window.into(), cx);
            for (row, label) in [(TRUNK, "main@origin"), (OLD_TRUNK, "main")] {
                let selector: &'static str =
                    Box::leak(format!("dest-label-{row}-{label}").into_boxed_str());
                assert!(cx.debug_bounds(selector).is_some(), "{row} reads {label}");
            }
            assert!(cx
                .debug_bounds(Box::leak(format!("dest-label-{TRUNK}-main").into_boxed_str()))
                .is_none());
        }
        // The remote's name leaves the remote's row alone, and Create
        // sends that change.
        retype(window, "main@origin", cx);
        assert_eq!(rows(cx), [TRUNK]);
        assert_eq!(current(&view, cx).as_deref(), Some(TRUNK));
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(made(&model, cx).1, [TIP, TRUNK]);
        let _ = std::fs::remove_dir_all(dir);

        // Where the two agree there is one row. It reads `main`, and the
        // remote's name still finds it.
        let (dir, model, window) = planted("merge-trunk-agrees", TIP, |_| {}, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        retype(window, "main@origin", cx);
        let found = view.read_with(cx, |view, cx| view.visible_dests(cx));
        assert_eq!(found, [OLD_TRUNK]);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        assert!(cx.debug_bounds("dest-label-uvkmrtpz-main").is_some());
        assert!(cx.debug_bounds("dest-label-uvkmrtpz-main@origin").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn related_parents_are_said_and_only_one_that_brings_nothing_stops_the_merge(
        cx: &mut TestAppContext,
    ) {
        // A parent already in the first parent's history: the old trunk,
        // which the stack was built on.
        let (dir, model, window) = planted_behind("merge-brings-nothing", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        crate::testing::press(window.into(), "down", cx);
        assert_eq!(current(&view, cx).as_deref(), Some(OLD_TRUNK));
        let stale = tray(&view, cx);
        assert_eq!(
            stale.lines[0],
            (
                "main is already in diff-virtualization's history. There is nothing to \
                 merge from it."
                    .to_owned(),
                true
            )
        );
        assert!(!stale.ready);
        // Create is off: Return makes nothing, and asks the backend for
        // nothing it would have to refuse.
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(done(&model, cx), None);
        assert_eq!(picks(&view, cx).2, Tray::Merge);
        view.read_with(cx, |view, _| assert_eq!(view.header.error, None));
        // Unpicked, the merge is on again.
        crate::testing::press(window.into(), "up", cx);
        assert!(tray(&view, cx).ready);
        let _ = std::fs::remove_dir_all(dir);

        // The other way round is a merge someone may want: a change that
        // another parent already holds, merged with it all the same. With
        // a bookmark to move, the line names what would do instead.
        let (dir, model, window) = planted_behind("merge-first-held", "nzpwlxvr", cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        retype(window, "virtualize", cx);
        assert_eq!(current(&view, cx).as_deref(), Some(TIP));
        let held = tray(&view, cx);
        assert_eq!(
            held.lines[0],
            (
                "diff-model is already in diff-virtualization's history. Moving diff-model \
                 to diff-virtualization would bring the same files without a merge."
                    .to_owned(),
                false
            )
        );
        assert!(held.ready);
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(made(&model, cx).1, ["nzpwlxvr", TIP]);
        let _ = std::fs::remove_dir_all(dir);

        // With none, starting a change there is the other way.
        let (dir, model, window) = planted_behind("merge-first-held-bare", "mvkortsq", cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        retype(window, "virtualize", cx);
        let bare = tray(&view, cx);
        assert_eq!(
            bare.lines[0].0,
            "**mvko** is already in diff-virtualization's history. Starting a change on \
             diff-virtualization would bring the same files without a merge."
        );
        assert!(bare.ready);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_box_is_offered_per_bookmark_and_warns_of_what_the_remote_holds(cx: &mut TestAppContext) {
        // `diff-model`: its remote holds a teammate's commit it lacks. The
        // box is there, unchecked though trunk is the one other parent,
        // and the line says why.
        let (dir, model, window) = planted_behind("merge-unmerged", "nzpwlxvr", cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        assert_eq!(current(&view, cx).as_deref(), Some(TRUNK));
        let opened = tray(&view, cx);
        assert_eq!(opened.boxes, [("diff-model".to_owned(), false)]);
        assert_eq!(opened.lines[0], (WARNING.to_owned(), true));
        assert!(opened.ready, "a warning, not a refusal");
        // Their commit picked as a parent too: the merge will hold it, and
        // there is nothing to warn of.
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        click_row(THEIRS, true, &mut vcx);
        let both = tray(&view, &mut vcx);
        assert_eq!(both.others, [TRUNK, THEIRS]);
        assert!(both.lines.iter().all(|(line, _)| line != WARNING));
        // The user can still check the box; it is theirs to decide.
        click("merge-move-diff-model", &mut vcx);
        assert_eq!(tray(&view, &mut vcx).boxes, [("diff-model".to_owned(), true)]);
        drop(model);
        let _ = std::fs::remove_dir_all(dir);

        // The old trunk carries trunk's own bookmark, one that is only on
        // the remote, and a local one: only the last gets a box.
        let (dir, model, window) = planted_behind("merge-boxes-trunk", OLD_TRUNK, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        assert_eq!(tray(&view, cx).boxes, [("swatch-hover-fix".to_owned(), true)]);
        let _ = std::fs::remove_dir_all(dir);
        // A bookmark torn between two changes gets none.
        let (dir, model, window) = planted_behind("merge-boxes-torn", "b41c77d0", cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        assert!(tray(&view, cx).boxes.is_empty());
        // A change with no bookmark: nothing to move, nothing to put back.
        let said = lines(&view, cx);
        assert!(said.contains(&"One operation: Undo removes the merge.".to_owned()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn return_creates_from_the_list_and_only_command_return_from_the_description(
        cx: &mut TestAppContext,
    ) {
        let (dir, model, window) = planted_behind("merge-keys", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);

        // In the description the keys are the text's: Return is a new
        // line, and the arrows move the caret, not the current row.
        focus_description(window, &view, cx);
        crate::testing::press(window.into(), "enter up up down", cx);
        assert_eq!(
            description(&view, cx),
            "Merge branch 'main' into diff-virtualization\n"
        );
        assert_eq!(current(&view, cx).as_deref(), Some(TRUNK));
        assert_eq!(done(&model, cx), None);
        // ⌘↵ creates from there.
        crate::testing::press(window.into(), "cmd-enter", cx);
        let (merge, parents) = made(&model, cx);
        assert_eq!(parents, [TIP, TRUNK]);
        // The description is stored as typed, the way Describe stores it.
        let node_description = find_node(&snapshot(&model, cx), &merge)
            .unwrap()
            .description
            .clone();
        assert_eq!(node_description, "Merge branch 'main' into diff-virtualization");
        let _ = std::fs::remove_dir_all(dir);

        // Return on the list creates, as it does from the filter.
        let (dir, model, window) = planted_behind("merge-keys-list", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        crate::testing::press(window.into(), "tab", cx);
        let on_list = window
            .update(cx, |_, window, cx| {
                view.read(cx).header.list_focus.is_focused(window)
            })
            .unwrap();
        assert!(on_list, "Tab from the filter reaches the list");
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(made(&model, cx).1, [TIP, TRUNK]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_refusal_shows_in_the_tray_which_stays_open(cx: &mut TestAppContext) {
        let (dir, model, window) = planted_behind("merge-refused", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        // The bookmark moves somewhere else, in a terminal, and no refresh
        // has told the tray: its box is still checked.
        model.read_with(cx, |model, _| {
            let path = std::path::PathBuf::from(&model.snapshot().unwrap().repo_path);
            model
                .host
                .backend()
                .move_bookmark(&path, "diff-virtualization", "mvkortsq")
                .unwrap();
        });
        assert_eq!(tray(&view, cx).boxes, [("diff-virtualization".to_owned(), true)]);
        crate::testing::press(window.into(), "enter", cx);
        view.read_with(cx, |view, _| {
            let error = view.header.error.as_deref().expect("the refusal is shown");
            assert!(
                error.ends_with("diff-virtualization is no longer on lwnouzpy"),
                "{error}"
            );
            assert_eq!(view.header.tray, Tray::Merge);
            assert!(!view.header.acting);
        });
        // The refusal came with a fresh snapshot: the tray now shows the
        // repository it was refused in, where the bookmark is elsewhere
        // and has no box here. Pressed again, Create makes the merge.
        assert!(tray(&view, cx).boxes.is_empty());
        assert_eq!(done(&model, cx), None);
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(made(&model, cx).1, [TIP, TRUNK]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Start a new change on `on` and select it: an empty, undescribed
    /// working copy, as `jj new` leaves one. Answers its id.
    fn fresh_working_copy(
        model: &Entity<AppModel>,
        on: &'static str,
        cx: &mut TestAppContext,
    ) -> String {
        model.update(cx, |model, cx| {
            model.mutate_quiet(cx, move |backend, path| backend.new_change(path, on))
        });
        cx.run_until_parked();
        let (working_copy, selected) = model.read_with(cx, |model, _| {
            let snapshot = model.snapshot().unwrap();
            assert_eq!(snapshot.working_copy_stands_for.as_deref(), Some(on));
            (snapshot.working_copy.clone(), model.ui().selected_node.clone())
        });
        assert_eq!(selected.as_deref(), Some(working_copy.as_str()));
        working_copy
    }

    #[gpui::test]
    fn an_empty_working_copy_stands_for_its_parent_which_stays_the_first_parent(
        cx: &mut TestAppContext,
    ) {
        let (dir, model, window) = planted_behind("merge-stand-in", TIP, cx);
        let view = workbench(window, cx);
        let working_copy = fresh_working_copy(&model, TIP, cx);
        send(&model, UiIntent::Merge, cx);

        // The tray starts from the parent: the branch's tip, whose
        // bookmark is on offer, with trunk picked as for the tip itself.
        let first =
            |cx: &mut TestAppContext| view.read_with(cx, |view, _| view.header.merge.first.clone());
        assert_eq!(first(cx).as_deref(), Some(TIP));
        assert_eq!(current(&view, cx).as_deref(), Some(TRUNK));
        let opened = tray(&view, cx);
        assert_eq!(opened.note, Some("the parent of your empty working copy"));
        assert_eq!(opened.parents, "1 diff-virtualization · 2 main@origin");
        assert_eq!(opened.boxes, [("diff-virtualization".to_owned(), true)]);
        // The working copy is not a parent to pick, and is not told that
        // it stays behind: jj abandons it.
        let rows = view.read_with(cx, |view, cx| view.visible_dests(cx));
        assert!(!rows.contains(&working_copy));
        assert!(!rows.contains(&TIP.to_owned()));
        assert!(lines(&view, cx)
            .iter()
            .all(|line| !line.starts_with("Your working copy")));
        // The graph marks the first parent too: it is not the selected row.
        let preview = view.read_with(cx, |view, _| view.rewrite_preview().unwrap());
        assert_eq!(preview.1, [TIP, TRUNK]);

        // A file is saved, and the watcher's refresh brings the news: the
        // working copy is work in progress now.
        let mut edited = snapshot(&model, cx);
        edited.working_copy_stands_for = None;
        let node = edited
            .nodes
            .iter_mut()
            .find(|node| node.id == working_copy)
            .unwrap();
        node.is_empty = false;
        node.commit_id = "feedc0de".into();
        model.update(cx, |model, cx| {
            model.apply_snapshot(std::sync::Arc::new(edited), cx)
        });
        cx.run_until_parked();
        // The first parent is what it was, and the line about work left
        // behind appears.
        assert_eq!(first(cx).as_deref(), Some(TIP));
        assert_eq!(picks(&view, cx).2, Tray::Merge);
        assert_eq!(tray(&view, cx).parents, "1 diff-virtualization · 2 main@origin");
        assert_eq!(tray(&view, cx).note, Some("the parent of your working copy"));
        let said = lines(&view, cx);
        let short = &working_copy[..4];
        assert!(
            said.iter()
                .any(|line| line.starts_with(&format!("Your working copy **{short}** stays"))),
            "{said:?}"
        );
        // With edits it is a change like any other, and can be picked.
        let rows = view.read_with(cx, |view, cx| view.visible_dests(cx));
        assert!(rows.contains(&working_copy));
        let _ = std::fs::remove_dir_all(dir);

        // A working copy with edits is taken at its word: selected, it is
        // the first parent itself.
        let (dir, model, window) = planted_behind("merge-no-stand-in", "ktpqsmxw", cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.header.merge.first.as_deref(), Some("ktpqsmxw"))
        });
        assert_eq!(tray(&view, cx).note, None);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn a_create_refused_because_the_working_copy_changed_leaves_the_tray_on_a_fresh_snapshot(
        cx: &mut TestAppContext,
    ) {
        let (dir, model, window) = planted_behind("merge-wc-changed", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        let stale = snapshot(&model, cx);
        // The working copy moves, in a terminal, and nothing has told
        // the tray: it still shows the one with edits on the tip.
        let moved = model.read_with(cx, |model, _| {
            let path = std::path::PathBuf::from(&stale.repo_path);
            let outcome = model.host.backend().new_change(&path, "mvkortsq").unwrap();
            outcome.target_change.unwrap()
        });
        assert_eq!(snapshot(&model, cx).working_copy, stale.working_copy);

        crate::testing::press(window.into(), "enter", cx);
        // No merge: the refusal is in the tray, which is still open, on
        // the first parent it had.
        view.read_with(cx, |view, _| {
            let error = view.header.error.as_deref().expect("the refusal is shown");
            assert!(error.contains("the working copy has changed"), "{error}");
            assert!(error.ends_with("no merge was made"), "{error}");
            assert_eq!(view.header.tray, Tray::Merge);
            assert_eq!(view.header.merge.first.as_deref(), Some(TIP));
        });
        assert_eq!(done(&model, cx), None);
        // And it is on a fresh snapshot: the working copy is the new one.
        let fresh = snapshot(&model, cx);
        assert_eq!(fresh.working_copy, moved);
        assert!(!fresh.nodes.iter().any(|node| node.parent_count > 1));

        // Create again, on what the tray now shows, makes the merge.
        crate::testing::press(window.into(), "enter", cx);
        assert_eq!(made(&model, cx).1, [TIP, TRUNK]);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A refusal is there to be read and answered: Create again, on what
    /// the tray now shows. So every word of it is on screen, wrapped, on
    /// lines of its own above the buttons, and not on the one line the
    /// closing row gives an error, where it was cut after "since t…".
    #[gpui::test]
    fn a_refusal_is_said_in_full_on_lines_of_its_own_above_the_buttons(
        cx: &mut TestAppContext,
    ) {
        let (dir, model, window) = planted_behind("merge-refusal-in-full", TIP, cx);
        let view = workbench(window, cx);
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        // The smallest window, where there is least room for it.
        vcx.simulate_resize(gpui::size(px(980.), px(640.)));
        send(&model, UiIntent::Merge, &mut vcx);
        assert!(vcx.debug_bounds("tray-refusal").is_none());

        let path = std::path::PathBuf::from(&snapshot(&model, &mut vcx).repo_path);
        model.read_with(&vcx, |model, _| {
            model.host.backend().new_change(&path, "mvkortsq").unwrap();
        });
        crate::testing::press(window.into(), "enter", &mut vcx);
        let said = view.read_with(&vcx, |view, _| {
            super::refusal(view.header.error.as_deref().expect("the refusal is shown"))
        });
        assert_eq!(
            said,
            "Could not create the merge: the working copy has changed since this merge \
             was set up; no merge was made"
        );

        let refusal = vcx.debug_bounds("tray-refusal").expect("the refusal is drawn");
        let create = vcx.debug_bounds("merge-create").expect("Create is drawn");
        let list = vcx
            .debug_bounds(Box::leak(format!("dest-row-{TRUNK}").into_boxed_str()))
            .expect("trunk's row is drawn");
        // It has the tray's width to itself, and more than one line of it.
        assert!(refusal.size.width >= list.size.width, "{refusal:?} {list:?}");
        assert!(refusal.size.height >= px(2. * 18.), "one line: {refusal:?}");
        assert!(refusal.bottom() <= create.top(), "{refusal:?} {create:?}");
        // The closing row does not say it again, cut short.
        assert!(vcx.debug_bounds("tray-error").is_none());

        // A second Create is not refused, and the line goes.
        crate::testing::press(window.into(), "enter", &mut vcx);
        assert_eq!(made(&model, &mut vcx).1, [TIP, TRUNK]);
        assert!(vcx.debug_bounds("tray-refusal").is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same on a real repository, where the working copy changes the
    /// way it does in life: a file is saved between the tray's last look
    /// and Create.
    #[gpui::test]
    fn a_file_saved_before_create_is_kept_and_the_merge_is_made_on_a_second_look(
        cx: &mut TestAppContext,
    ) {
        use jiji_core::RepoBackend as _;
        use std::path::Path;

        let dir = crate::testing::scratch("merge-saved-file");
        let repo = crate::testing::jj_repo(&dir, "repo");
        let root = Path::new(&repo);
        let backend = jiji_core::JjBackend::default();
        // base ── tip (feature) ── @ (empty), and `side` beside the tip.
        let change = |on: Option<&str>, file: &str, title: &str| {
            if let Some(on) = on {
                backend.new_change(root, on).unwrap();
            }
            std::fs::write(root.join(file), title).unwrap();
            let id = backend.refresh(root).unwrap().working_copy;
            backend.describe(root, &id, title).unwrap();
            id
        };
        let base = change(None, "base.txt", "base");
        let side = change(Some(&base), "side.txt", "side");
        let tip = change(Some(&base), "tip.txt", "tip");
        backend.create_bookmark(root, "feature", &tip).unwrap();
        backend.new_change(root, &tip).unwrap();
        let shown = backend.refresh(root).unwrap();
        let working_copy = shown.working_copy.clone();
        assert_eq!(shown.working_copy_stands_for.as_deref(), Some(tip.as_str()));

        let model = crate::testing::install(&dir, cx);
        // Planted, so no watcher refreshes behind the test's back.
        model.update(cx, |model, cx| model.plant_repo(shown, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.header.merge.first.as_deref(), Some(tip.as_str()))
        });
        // No trunk here: the other parent is picked by hand.
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        click_row(&side, false, &mut vcx);
        assert_eq!(tray(&view, &mut vcx).others, [side.as_str()]);
        assert!(lines(&view, &mut vcx)
            .iter()
            .all(|line| !line.starts_with("Your working copy")));

        // The save, then Create before any refresh.
        std::fs::write(root.join("saved.txt"), "saved in the meantime
").unwrap();
        crate::testing::press(window.into(), "enter", &mut vcx);
        view.read_with(&vcx, |view, _| {
            let error = view.header.error.as_deref().expect("the refusal is shown");
            assert!(error.contains("the working copy has changed"), "{error}");
            assert_eq!(view.header.tray, Tray::Merge);
            assert_eq!(view.header.merge.first.as_deref(), Some(tip.as_str()));
        });
        // The tray is on the snapshot the refusal left: the save is in
        // the working copy's change, which is work in progress now, and
        // the tray says what happens to it.
        let fresh = snapshot(&model, &mut vcx);
        assert_eq!(fresh.working_copy, working_copy);
        assert!(!find_node(&fresh, &working_copy).unwrap().is_empty);
        assert_eq!(fresh.working_copy_stands_for, None);
        assert!(!fresh.nodes.iter().any(|node| node.parent_count > 1));
        assert!(lines(&view, &mut vcx)
            .iter()
            .any(|line| line.starts_with("Your working copy")));
        assert_eq!(tray(&view, &mut vcx).others, [side.as_str()]);

        // Pressed again, Create makes the merge of the same parents, and
        // the saved file is where it was saved: in its own change.
        crate::testing::press(window.into(), "enter", &mut vcx);
        let (_, parents) = made(&model, &mut vcx);
        assert_eq!(parents, [tip.clone(), side]);
        let kept = backend.change_detail(root, &working_copy).unwrap();
        let files: Vec<&str> = kept.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(files, ["saved.txt"]);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[gpui::test]
    fn the_row_the_tray_picked_follows_trunk_until_the_user_picks_one(cx: &mut TestAppContext) {
        let (dir, model, window) = planted_behind("merge-follows-trunk", TIP, cx);
        let view = workbench(window, cx);
        send(&model, UiIntent::Merge, cx);
        assert_eq!(current(&view, cx).as_deref(), Some(TRUNK));
        // A fetch moves trunk on while the tray is open.
        let moved_on = |from: &RepoSnapshot, id: &str, onto: &str| {
            let mut next = from.clone();
            let mut newer = find_node(&next, TRUNK).unwrap().clone();
            newer.id = id.into();
            newer.change_id = id.into();
            newer.parents = vec![onto.into()];
            newer.description = "release: one more".into();
            next.nodes.iter_mut().for_each(|node| {
                node.remote_bookmarks.retain(|name| name != "main@origin");
                if node.id == onto {
                    node.bookmarks.clear();
                }
            });
            let at = next.nodes.iter().position(|node| node.id == onto).unwrap();
            next.nodes.insert(at, newer);
            next.trunk_target = Some(id.into());
            next
        };
        let first = snapshot(&model, cx);
        let second = moved_on(&first, "trnkmvdn", TRUNK);
        model.update(cx, |model, cx| {
            model.apply_snapshot(std::sync::Arc::new(second.clone()), cx)
        });
        cx.run_until_parked();
        // The current row moved with it, and the first parent did not.
        assert_eq!(current(&view, cx).as_deref(), Some("trnkmvdn"));
        view.read_with(cx, |view, _| {
            assert_eq!(view.header.merge.first.as_deref(), Some(TIP))
        });
        assert_eq!(tray(&view, cx).parents, "1 diff-virtualization · 2 main@origin");

        // The user picks a row of their own: the next fetch leaves it.
        crate::testing::press(window.into(), "up", cx);
        let picked = current(&view, cx).expect("a row is current");
        assert_ne!(picked, "trnkmvdn");
        let third = moved_on(&second, "trnkgain", "trnkmvdn");
        model.update(cx, |model, cx| {
            model.apply_snapshot(std::sync::Arc::new(third), cx)
        });
        cx.run_until_parked();
        assert_eq!(current(&view, cx), Some(picked));
        assert_eq!(picks(&view, cx).2, Tray::Merge);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn git(at: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(at)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// What this version promises: the merge made here goes out through
    /// Bookmarks → Push. On a repository with a bare remote, where the
    /// branch is published and trunk has moved on since: the tray, Create,
    /// then the Bookmarks page's Push. The remote's branch is then the
    /// merge, its first parent the tip that was published before and its
    /// second the commit the remote's trunk names.
    #[gpui::test]
    fn a_merge_made_here_is_pushed_from_bookmarks_as_the_branchs_new_tip(
        cx: &mut TestAppContext,
    ) {
        use jiji_core::RepoBackend as _;
        use std::path::Path;

        let dir = crate::testing::scratch("merge-pushed");
        let repo = crate::testing::jj_repo(&dir, "repo");
        let root = Path::new(&repo);
        // The commits are someone's whatever machine runs this: a push
        // refuses a commit with no author.
        std::fs::write(
            root.join(".jj/repo/config.toml"),
            "[user]\nname = \"Test\"\nemail = \"test@example.com\"\n",
        )
        .unwrap();
        let bare = dir.join("origin.git");
        std::fs::create_dir(&bare).unwrap();
        git(&bare, &["init", "--bare", "--quiet"]);
        git(root, &["remote", "add", "origin", bare.to_str().unwrap()]);

        let backend = jiji_core::JjBackend::default();
        let change = |on: Option<&str>, file: &str, title: &str| {
            if let Some(on) = on {
                backend.new_change(root, on).unwrap();
            }
            std::fs::write(root.join(file), title).unwrap();
            let id = backend.refresh(root).unwrap().working_copy;
            backend.describe(root, &id, title).unwrap();
            id
        };
        let push = |name: &str| {
            backend
                .push_bookmarks(root, &[name.to_owned()], Some("origin"))
                .unwrap()
        };
        // base ── tip (feature-x, published) and base ── release (main,
        // published after it): the branch is one commit behind trunk.
        let base = change(None, "base.txt", "base");
        backend.create_bookmark(root, "main", &base).unwrap();
        push("main");
        let tip = change(Some(&base), "importer.txt", "Add the importer");
        backend.create_bookmark(root, "feature-x", &tip).unwrap();
        push("feature-x");
        let release = change(Some(&base), "release.txt", "release: cut 1.4");
        backend.move_bookmark(root, "main", &release).unwrap();
        push("main");
        backend.new_change(root, &tip).unwrap();
        let published = git(&bare, &["rev-parse", "feature-x"]);
        let remote_trunk = git(&bare, &["rev-parse", "main"]);

        let model = crate::testing::install_offline(&dir, cx);
        model.update(cx, |model, cx| {
            model.plant_repo(backend.refresh(root).unwrap(), cx)
        });
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let view = workbench(window, cx);

        // The tray, on the empty working copy that stands for the tip:
        // trunk is picked, the description is written, the box is checked.
        send(&model, UiIntent::Merge, cx);
        let opened = tray(&view, cx);
        assert_eq!(opened.parents, "1 feature-x · 2 main");
        assert_eq!(opened.boxes, [("feature-x".to_owned(), true)]);
        assert_eq!(description(&view, cx), "Merge branch 'main' into feature-x");
        crate::testing::press(window.into(), "enter", cx);
        let (merge, parents) = made(&model, cx);
        assert_eq!(parents, [tip.clone(), release.clone()]);
        // Nothing has gone out yet.
        assert_eq!(git(&bare, &["rev-parse", "feature-x"]), published);

        // Bookmarks → Push, on the branch's row.
        model.update(cx, |model, cx| {
            model.go_to_section(crate::app::Section::Bookmarks, cx)
        });
        let mut vcx = VisualTestContext::from_window(window.into(), cx);
        vcx.run_until_parked();
        let push_button = vcx
            .debug_bounds("bookmark-push-feature-x")
            .expect("the branch's row offers Push");
        vcx.simulate_click(push_button.center(), Modifiers::none());
        vcx.run_until_parked();
        let pushed = model.read_with(&vcx, |model, _| {
            let crumb = model.ui().last_mutation.as_ref().expect("the push ran");
            crumb.outcome.summary.clone()
        });
        assert_eq!(pushed, "Pushed feature-x to origin");

        // The remote, read with git: the branch is the merge, on top of
        // what was published, with the remote's trunk as its second parent.
        let merge_commit = {
            let snapshot = snapshot(&model, &mut vcx);
            let node = find_node(&snapshot, &merge).unwrap();
            git(root, &["rev-parse", &node.commit_id])
        };
        assert_eq!(git(&bare, &["rev-parse", "feature-x"]), merge_commit);
        assert_eq!(git(&bare, &["rev-parse", "feature-x^1"]), published);
        assert_eq!(git(&bare, &["rev-parse", "feature-x^2"]), remote_trunk);
        assert_eq!(
            git(&bare, &["log", "-1", "--format=%s", "feature-x"]),
            "Merge branch 'main' into feature-x"
        );
        // It is a merge of the two, and no more.
        assert_eq!(git(&bare, &["log", "-1", "--format=%p", "feature-x"]).split(' ').count(), 2);
        // And trunk on the remote is where it was.
        assert_eq!(git(&bare, &["rev-parse", "main"]), remote_trunk);
        let _ = std::fs::remove_dir_all(dir);
    }
}
