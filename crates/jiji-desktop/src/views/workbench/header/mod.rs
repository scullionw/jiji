//! The change header: what the change is and what you can do with it,
//! then where it sits and how its diff is shown — so the diff keeps the
//! pane. Panels (describe, rebase, split, …) open below as trays that push
//! the diff down rather than float over it.

mod bars;
mod converge;
mod merge_tray;
mod panel;
mod split_tray;
#[cfg(test)]
pub(in crate::views::workbench) mod testing;
mod trays;

use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    div, prelude::*, px, AnyElement, App, Context, Entity, FocusHandle, ScrollHandle, Task,
    UniformListScrollHandle, Window,
};
use jiji_core::snapshot::{
    ChangeDiff, GraphNode, MutationOutcome, NodeKind, RebaseMode, RebaseRequest, RepoSnapshot,
};

use super::diffpane::FileTree;
use super::WorkbenchView;
use crate::app::UiIntent;
use crate::host::HostResult;
use crate::logic::inspect::{
    action_availability, descendants_of, find_node, rebase_changes_nothing, rebase_destinations,
    squash_destinations, summary_of, CompareMode,
};
use crate::logic::merge::{can_merge, merge_candidates};
use crate::logic::picker::{chosen, matches_filter, toggle_mark};
use crate::logic::split::{self, selection_ready, split_payload, split_summary, Selection};
use crate::theme::{theme, Theme, TEXT_M, TEXT_S};
use crate::ui::focus::Return;
use crate::ui::motion::unfold;
use crate::ui::ScrollY as _;
use crate::ui::{selectable, v_flex, InputEvent, NodeExt as _, PopoverState, TextInput};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Confirm {
    Parallelize,
    Squash,
    Abandon,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SplitDestination {
    Stack,
    Sibling,
    Existing,
}

#[derive(Clone, PartialEq, Eq)]
enum CopyAction {
    Separate,
    Abandon(String),
}

/// The one tray open under the header, if any.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Tray {
    None,
    Edit,
    Compare,
    Converge,
    Confirm(Confirm),
    Rebase,
    Absorb,
    /// New Merge Change: the selected change and the parents picked.
    Merge,
    Split,
    Bookmark,
    /// Rename or delete the named bookmark.
    Manage(String),
}

pub(super) struct HeaderState {
    /// The change the state belongs to; everything resets when it moves.
    node: Option<String>,
    /// Head first. The oldest selected change owns a range's trays.
    range: Vec<String>,
    pub(super) tray: Tray,
    body_open: bool,
    /// A mutation from this header is in flight.
    pub(super) acting: bool,
    error: Option<String>,
    pub(super) editor: Entity<TextInput>,
    draft_restored: bool,
    /// The (repo, change, description) the open editor started from.
    editing_from: Option<(String, String, String)>,
    /// Only generated text depends on a particular diff.
    suggested_commit: Option<String>,
    bookmark_name: Entity<TextInput>,
    rename: Entity<TextInput>,
    rebase_mode: RebaseMode,
    rebase_check: Option<trays::RebaseCheck>,
    absorb: Option<trays::AbsorbCheck>,
    /// The current row of the open destination list: the picked
    /// destination of a rebase or a move-into, and where the list's keys
    /// are.
    pub(super) dest: Option<String>,
    pub(super) dest_hover: Option<String>,
    /// The open list takes several picks: its rows can be marked.
    pub(super) multi: bool,
    /// The marked rows of such a list, in the order they were marked.
    /// With any, they are the choice and `dest` is only the current row.
    pub(super) parents: Vec<String>,
    /// Filters whichever destination list is open.
    filter: Entity<TextInput>,
    pub(super) split: Rc<Selection>,
    split_desc: Entity<TextInput>,
    review_plan: Option<(
        Rc<jiji_core::review::Status>,
        std::sync::Arc<jiji_core::review::Document>,
    )>,
    split_dest: SplitDestination,
    select_all_files: bool,
    pub(super) merge: merge_tray::MergeState,
    convergence: Option<converge::Panel>,
    diverge_confirm: Option<(CopyAction, String)>,
    diverge_error: Option<String>,
    pub(super) more: PopoverState,
    files: PopoverState,
    /// A CI re-run asked from this header: PR number, in flight, outcome.
    rerun: Option<(u64, bool, Option<String>)>,
    tray_focus: FocusHandle,
    /// The destination list: one stop, after the filter, whose arrows
    /// travel its rows.
    list_focus: FocusHandle,
    /// Where focus goes back to when the open tray closes.
    back: Return,
    dest_scroll: UniformListScrollHandle,
    files_scroll: UniformListScrollHandle,
    files_cursor: usize,
    facts_scroll: ScrollHandle,
}

impl HeaderState {
    fn selection(&self) -> &[String] {
        if self.range.is_empty() {
            self.node.as_slice()
        } else {
            &self.range
        }
    }

    fn rebase_request(&self, destinations: &[String]) -> RebaseRequest {
        RebaseRequest {
            sources: self.selection().to_vec(),
            destinations: destinations.to_vec(),
            mode: self.rebase_mode,
        }
    }

    fn sources(&self, confirm: Confirm) -> &[String] {
        match (confirm, self.selection()) {
            (Confirm::Squash, [ids @ .., _]) if !ids.is_empty() => ids,
            (_, all) => all,
        }
    }

    pub(super) fn new(window: &mut Window, cx: &mut Context<WorkbenchView>) -> Self {
        Self {
            node: None,
            range: Vec::new(),
            tray: Tray::None,
            body_open: false,
            acting: false,
            error: None,
            editor: cx.new(|cx| {
                TextInput::new(window, cx)
                    .multiline(4, 12)
                    .spell_checked()
                    .placeholder("Summary line")
                    .label("Description")
            }),
            draft_restored: false,
            editing_from: None,
            suggested_commit: None,
            bookmark_name: cx.new(|cx| {
                TextInput::new(window, cx)
                    .placeholder("new-bookmark-name")
                    .label("Bookmark name")
            }),
            rename: cx.new(|cx| TextInput::new(window, cx).label("Bookmark name")),
            rebase_mode: RebaseMode::Stack,
            rebase_check: None,
            absorb: None,
            dest: None,
            dest_hover: None,
            multi: false,
            parents: Vec::new(),
            filter: cx.new(|cx| {
                TextInput::new(window, cx)
                    .placeholder("filter by id, title, or bookmark")
                    .label("Filter changes")
            }),
            split: Rc::default(),
            review_plan: None,
            split_desc: cx.new(|cx| {
                TextInput::new(window, cx)
                    .multiline(2, 6)
                    .placeholder("Summary line for the carved-out change")
                    .label("Description of the new change")
            }),
            split_dest: SplitDestination::Stack,
            select_all_files: false,
            merge: merge_tray::MergeState::new(window, cx),
            convergence: None,
            diverge_confirm: None,
            diverge_error: None,
            more: PopoverState::new(cx),
            files: PopoverState::new(cx),
            rerun: None,
            tray_focus: cx.focus_handle(),
            list_focus: cx.focus_handle().tab_stop(true),
            back: Return::default(),
            dest_scroll: UniformListScrollHandle::new(),
            files_scroll: UniformListScrollHandle::new(),
            files_cursor: 0,
            facts_scroll: ScrollHandle::new(),
        }
    }

    pub(super) fn inputs(&self) -> [&Entity<TextInput>; 6] {
        [
            &self.editor,
            &self.bookmark_name,
            &self.rename,
            &self.filter,
            &self.split_desc,
            &self.merge.description,
        ]
    }
}

fn kind_glyph(kind: NodeKind) -> &'static str {
    match kind {
        NodeKind::WorkingCopy => "@",
        NodeKind::Mutable => "○",
        NodeKind::Immutable => "◆",
    }
}

fn title_or_none(description: &str) -> &str {
    let title = summary_of(description);
    if title.is_empty() {
        "no description"
    } else {
        title
    }
}

impl WorkbenchView {
    // ── State ──

    /// Follow the selection: another change starts with a clean header,
    /// and an editor left open keeps its text as a draft.
    pub(super) fn sync_header(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (range, node) = self.subject(cx);
        let range = range.unwrap_or_default();
        let node = range.last().cloned().or(node);
        if self.header.node == node && self.header.range == range {
            return;
        }
        self.keep_open_draft(cx);
        let had_tray = self.header.tray != Tray::None;
        let header = &mut self.header;
        header.node = node;
        header.facts_scroll.set_offset(gpui::Point::default());
        header.range = range;
        header.tray = Tray::None;
        header.body_open = false;
        header.acting = false;
        header.error = None;
        header.rebase_mode = RebaseMode::Stack;
        header.rebase_check = None;
        header.absorb = None;
        header.convergence = None;
        header.dest = None;
        header.dest_hover = None;
        header.multi = false;
        header.parents.clear();
        header.split = Rc::default();
        header.review_plan = None;
        header.select_all_files = false;
        header.split_dest = SplitDestination::Stack;
        header.diverge_confirm = None;
        header.diverge_error = None;
        header.more.close(window, cx);
        header.files.close(window, cx);
        if had_tray {
            window.focus(&self.focus, cx);
            self.header.back.give_back(window, cx);
        }
    }

    pub(super) fn header_node(&self) -> Option<&GraphNode> {
        find_node(&self.snapshot, self.header.node.as_deref()?)
    }

    /// Split coordinates belong to the selected change's own, up-to-date diff.
    fn split_diff(&self) -> Option<&Arc<ChangeDiff>> {
        let (key, diff) = self.diff.loaded.as_ref()?;
        (self.diff.fresh() && key.editable() && Some(&key.id) == self.header.node.as_ref())
            .then_some(diff)
    }

    pub(super) fn open_drop_rebase(
        &mut self,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.header.range.is_empty() || !self.range_enabled() || !self.linear_range() {
            return;
        }
        if self.header.tray != Tray::Rebase {
            self.toggle_tray(Tray::Rebase, window, cx);
        }
        self.header.rebase_mode = RebaseMode::Only;
        self.header.parents = vec![target];
        self.header.rebase_check = None;
        self.header.error = None;
        window.focus(&self.header.tray_focus, cx);
        cx.notify();
    }

    /// Dragging a checked file carries the exact checked parts. An
    /// unrelated file starts a fresh one-file plan.
    pub(super) fn press_edits(&mut self, file: Option<usize>, at: gpui::Point<gpui::Pixels>) {
        use crate::logic::dnd::Payload;
        let Some(node) = self.header_node().filter(|n| n.kind != NodeKind::Immutable) else {
            return;
        };
        let Some(diff) = self.split_diff() else {
            return;
        };
        let path = file
            .and_then(|i| diff.files.get(i))
            .map(|f| f.path.as_str());
        let payload = if self.header.tray == Tray::Split
            && !self.header.split.is_empty()
            && path.is_none_or(|p| self.header.split.contains_key(p))
        {
            Payload::Checked
        } else if let Some(p) = path {
            Payload::File(p.to_owned())
        } else {
            return;
        };
        let id = node.id.clone();
        self.press_drag(&id, at, payload);
    }

    pub(super) fn open_drop_edits(
        &mut self,
        source: &str,
        payload: crate::logic::dnd::Payload,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use crate::logic::dnd::Payload;
        if self.header.node.as_deref() != Some(source) || self.split_diff().is_none() {
            return;
        }
        match payload {
            Payload::Checked
                if self.header.tray == Tray::Split && !self.header.split.is_empty() => {}
            Payload::File(path) => {
                if self.header.tray != Tray::Split {
                    self.toggle_tray(Tray::Split, window, cx);
                }
                self.header.split = Rc::new(Selection::from([(path, split::SplitPick::All)]));
                self.header.review_plan = None;
            }
            _ => return,
        }
        self.open_move_tray(target, false, window, cx);
    }

    /// A Shift-drop opens the same Move panel as a line or hunk action.
    pub(super) fn open_squash_into(
        &mut self,
        target: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_move_tray(target, true, window, cx);
    }

    fn open_move_tray(
        &mut self,
        target: String,
        all: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.header.tray != Tray::Split {
            self.toggle_tray(Tray::Split, window, cx);
        }
        self.header.split_dest = SplitDestination::Existing;
        self.header.select_all_files = all;
        self.header.dest = Some(target.clone());
        self.header
            .filter
            .update(cx, |input, cx| input.set_text("", cx));
        if let Some(row) = self.visible_dests(cx).iter().position(|id| *id == target) {
            self.header
                .dest_scroll
                .scroll_to_item(row, gpui::ScrollStrategy::Center);
        }
        self.select_dropped_files();
        window.focus(&self.header.tray_focus, cx);
        cx.notify();
    }

    pub(super) fn select_dropped_files(&mut self) {
        if self.header.tray != Tray::Split || !self.header.select_all_files {
            return;
        }
        if let Some(diff) = self.split_diff() {
            self.header.split = Rc::new(
                diff.files
                    .iter()
                    .map(|f| (f.path.clone(), split::SplitPick::All))
                    .collect(),
            );
            self.header.select_all_files = false;
        }
    }

    pub(super) fn split_picks(&self) -> Option<Rc<Selection>> {
        (self.header.tray == Tray::Split && !self.header.acting && self.split_diff().is_some())
            .then(|| self.header.split.clone())
    }

    pub(super) fn pick_part(&mut self, file: usize, part: split::Part, cx: &mut Context<Self>) {
        if self.split_picks().is_none()
            || (self.diff.expanded_file() == Some(file) && part != split::Part::File)
        {
            return;
        }
        let Some(diff) = self.split_diff().cloned() else {
            return;
        };
        if let Some(file) = diff.files.get(file) {
            part.toggle(Rc::make_mut(&mut self.header.split), file);
            self.header.error = None;
            cx.notify();
        }
    }

    pub(super) fn refresh_split_selection(&mut self, next: &RepoSnapshot) {
        if self.header.tray != Tray::Split
            || (!self.header.select_all_files && self.header.split.is_empty())
        {
            return;
        }
        let Some(node) = self.header_node() else {
            return;
        };
        if next.repo_path == self.snapshot.repo_path
            && find_node(next, &node.id).is_some_and(|next| next.commit_id == node.commit_id)
        {
            return;
        }
        self.header.split = Rc::default();
        self.header.review_plan = None;
        self.header.select_all_files = false;
        if !self.header.acting {
            self.header.error = Some("This change was edited. Select the files or lines again.".into());
        }
    }

    /// File what an open describe editor holds as the change's draft. Every
    /// way the editor goes away without saving comes through here,
    /// including the view itself being dropped (see `WorkbenchView::new`).
    pub(super) fn keep_open_draft(&mut self, cx: &mut App) {
        if self.header.tray != Tray::Edit {
            return;
        }
        if let Some((repo, id, base)) = self.header.editing_from.take() {
            let text = self.header.editor.read(cx).text().to_owned();
            let commit = self.header.suggested_commit.take();
            self.app.update(cx, |model, _| {
                model.keep_draft(&repo, &id, &base, text, commit)
            });
        }
    }

    /// Whether Esc has a tray (or menu) to close here.
    pub(super) fn dismiss_header(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.header.more.is_open() || self.header.files.is_open() {
            self.header.more.close(window, cx);
            self.header.files.close(window, cx);
            cx.notify();
            return true;
        }
        if self.header.diverge_confirm.take().is_some() {
            cx.notify();
            return true;
        }
        if self.header.tray == Tray::None {
            return false;
        }
        self.close_tray(window, cx);
        true
    }

    pub(super) fn close_tray(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.keep_open_draft(cx);
        self.header.tray = Tray::None;
        self.header.rebase_check = None;
        self.header.absorb = None;
        self.header.convergence = None;
        self.header.error = None;
        self.header.dest_hover = None;
        window.focus(&self.focus, cx);
        self.header.back.give_back(window, cx);
        cx.notify();
    }

    /// A tray opens: remember where focus was, unless another tray was
    /// open — focus goes back to where the first one was opened from.
    fn hold_return(&mut self, window: &Window, cx: &App) {
        if self.header.tray == Tray::None {
            self.header.back.take(window, cx);
        }
    }

    /// Open a tray (or close it when it is the one already open). Trays
    /// are exclusive: opening one closes whatever else was.
    fn toggle_tray(&mut self, tray: Tray, window: &mut Window, cx: &mut Context<Self>) {
        if self.header.tray == tray {
            self.close_tray(window, cx);
            return;
        }
        self.keep_open_draft(cx);
        self.hold_return(window, cx);
        let header = &mut self.header;
        header.tray = tray.clone();
        header.split_dest = SplitDestination::Stack;
        header.error = None;
        header.more.close(window, cx);
        header.files.close(window, cx);
        header.dest = None;
        header.dest_hover = None;
        header.multi = false;
        header.parents.clear();
        header.rebase_mode = RebaseMode::Stack;
        header.rebase_check = None;
        header.absorb = None;
        header.convergence = None;
        header.split = Rc::default();
        header.review_plan = None;
        header.select_all_files = false;
        header.filter.update(cx, |input, cx| input.set_text("", cx));
        self.header.dest_scroll = UniformListScrollHandle::new();
        match &tray {
            Tray::Bookmark => self.header.bookmark_name.update(cx, |input, cx| {
                input.set_text("", cx);
                input.focus(window, cx);
            }),
            Tray::Manage(name) => {
                let name = name.clone();
                self.header.rename.update(cx, |input, cx| {
                    input.set_text(name, cx);
                    input.focus(window, cx);
                });
            }
            Tray::Rebase => {
                // Rebase takes several destinations. A merge starts with
                // its parents marked, when all of them are in the list:
                // the rebase is then whatever the user changes in them.
                self.header.multi = true;
                if !self.header.range.is_empty() {
                    self.header.rebase_mode = RebaseMode::Only;
                }
                if let Some(node) = self.header_node().filter(|node| {
                    node.parents.len() > 1 && node.parent_count as usize == node.parents.len()
                }) {
                    self.header.parents = node.parents.clone();
                }
                self.focus_filter_or_list(window, cx)
            }
            Tray::Compare => self.focus_filter_or_list(window, cx),
            Tray::Converge => self.open_convergence(window, cx),
            Tray::Merge => self.open_merge(window, cx),
            Tray::Split => {
                self.header.split_desc.update(cx, |input, cx| {
                    input.set_text("", cx);
                    input.set_rows(None, cx);
                });
                self.show_editable_diff(cx);
                window.focus(&self.header.tray_focus, cx);
            }
            _ => window.focus(&self.header.tray_focus, cx),
        }
        cx.notify();
    }

    /// The filter shows only for long lists; without it the list itself
    /// takes the keys.
    fn focus_filter_or_list(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.dest_candidates().len() > 6 {
            self.header
                .filter
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&self.header.list_focus, cx);
        }
    }

    pub(super) fn open_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(node) = self.header_node() else {
            return;
        };
        let (id, description) = (node.id.clone(), node.description.clone());
        let repo = self.snapshot.repo_path.clone();
        let kept = self
            .app
            .read(cx)
            .draft_for(&repo, &id, &description)
            .cloned();
        self.keep_open_draft(cx);
        self.hold_return(window, cx);
        self.header.draft_restored = kept.is_some();
        let (text, commit) = match kept {
            Some(draft) => (draft.text, draft.suggested_commit),
            None => (description.clone(), None),
        };
        self.header.editing_from = Some((repo, id, description));
        self.header.suggested_commit = commit;
        self.header.tray = Tray::Edit;
        self.header.error = None;
        self.header.more.close(window, cx);
        self.header.editor.update(cx, |input, cx| {
            input.set_text(text, cx);
            input.set_rows(None, cx);
            input.set_disabled(false, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    fn discard_editor_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((repo, id, base)) = self.header.editing_from.clone() else {
            return;
        };
        self.app
            .update(cx, |model, _| model.discard_draft(&repo, &id));
        self.header.draft_restored = false;
        self.header.suggested_commit = None;
        self.header.editor.update(cx, |input, cx| {
            input.set_text(base, cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    /// The shape every header mutation shares: one at a time, its error
    /// inline in the tray that asked (which stays open), the tray closing
    /// on success.
    fn run_panel(
        &mut self,
        task: Task<HostResult<MutationOutcome>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.header.acting = true;
        self.header.error = None;
        let for_node = self.header.node.clone();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.header.acting = false;
                match result {
                    Ok(_) => {
                        // The mutation may already have moved the selection
                        // (and reset this header) — only close what is ours.
                        if this.header.node == for_node && this.header.tray != Tray::None {
                            this.header.editing_from = None;
                            this.header.tray = Tray::None;
                            window.focus(&this.focus, cx);
                            this.header.back.give_back(window, cx);
                        }
                    }
                    Err(error) => this.header.error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_description(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.header.acting {
            return;
        }
        use jiji_core::snapshot::MetadataEdit;
        let Some((repo, id, original)) = self.header.editing_from.clone() else {
            return;
        };
        let text = self.header.editor.read(cx).text().to_owned();
        let change = id.clone();
        let commit = self.header.suggested_commit.clone();
        let task = self.app.update(cx, |model, cx| {
            model.mutate(cx, move |backend, path| {
                let edit = match commit.as_deref() {
                    Some(commit) => MetadataEdit::DescribeVersion {
                        text: &text,
                        commit,
                    },
                    None => MetadataEdit::DescribeIfUnchanged {
                        text: &text,
                        original: &original,
                    },
                };
                backend.edit_metadata(path, &change, edit)
            })
        });
        let app = self.app.clone();
        let saved = cx.spawn(async move |_, cx| {
            let outcome = task.await?;
            app.update(cx, |model, _| model.discard_draft(&repo, &id));
            Ok(outcome)
        });
        self.run_panel(saved, window, cx);
    }

    fn mutate_node(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
        action: impl FnOnce(
                &dyn jiji_core::RepoBackend,
                &std::path::Path,
                &str,
            ) -> Result<MutationOutcome, jiji_core::BackendError>
            + Send
            + 'static,
    ) {
        if self.header.acting {
            return;
        }
        let Some(id) = self.header.node.clone() else {
            return;
        };
        let task = self.app.update(cx, |model, cx| {
            model.mutate(cx, move |backend, path| action(backend, path, &id))
        });
        self.run_panel(task, window, cx);
    }

    /// The candidates of whichever destination list is open, filtered.
    fn dest_candidates(&self) -> Vec<&GraphNode> {
        let Some(id) = self.header.node.as_deref() else {
            return Vec::new();
        };
        match self.header.tray {
            Tray::Rebase => {
                let mode = self.header.rebase_mode;
                let mut list = rebase_destinations(&self.snapshot, id, mode == RebaseMode::Stack);
                list.retain(|n| !self.header.range.contains(&n.id)
                    && (mode != RebaseMode::Before || n.kind != NodeKind::Immutable));
                list
            }
            Tray::Merge => match &self.header.merge.first {
                Some(first) => merge_candidates(&self.snapshot, first),
                None => Vec::new(),
            },
            Tray::Split => squash_destinations(&self.snapshot, id),
            Tray::Compare => self.snapshot.nodes.iter().filter(|n| n.id != id).collect(),
            _ => Vec::new(),
        }
    }

    fn visible_dests(&self, cx: &App) -> Vec<String> {
        let query = self.header.filter.read(cx).text().trim().to_lowercase();
        self.dest_candidates()
            .into_iter()
            .filter(|node| matches_filter(node, &query))
            .map(|node| node.id.clone())
            .collect()
    }

    /// Whether the open tray is picking from its destination list.
    pub(super) fn picking(&self) -> bool {
        match self.header.tray {
            Tray::Rebase | Tray::Compare | Tray::Merge => true,
            Tray::Split => self.header.split_dest == SplitDestination::Existing,
            _ => false,
        }
    }

    /// The current row, when the list shows it. A row the filter has
    /// hidden is never acted on: whoever confirms sees what they confirm.
    pub(super) fn current_dest(&self, cx: &App) -> Option<String> {
        let dest = self.header.dest.as_ref()?;
        self.visible_dests(cx)
            .contains(dest)
            .then(|| dest.clone())
    }

    /// The filter's text changed: its top match is the current row, as in
    /// the command palette, so Return acts on what the typing found.
    fn filter_changed(&mut self, cx: &mut Context<Self>) {
        if !self.picking() {
            return;
        }
        self.header.dest = self.visible_dests(cx).into_iter().next();
        self.header
            .dest_scroll
            .scroll_to_item(0, gpui::ScrollStrategy::Top);
        self.picked_by_hand(cx);
    }

    /// A new snapshot: a current row or a mark whose change is gone from
    /// the list goes with it.
    pub(super) fn drop_gone_picks(&mut self) {
        if !self.picking() {
            return;
        }
        let listed: HashSet<&str> = self
            .dest_candidates()
            .into_iter()
            .map(|node| node.id.as_str())
            .collect();
        let dest_gone = self
            .header
            .dest
            .as_deref()
            .is_some_and(|dest| !listed.contains(dest));
        let kept: Vec<String> = self
            .header
            .parents
            .iter()
            .filter(|mark| listed.contains(mark.as_str()))
            .cloned()
            .collect();
        if dest_gone {
            self.header.dest = None;
        }
        self.header.parents = kept;
    }

    /// The user moved the current row or changed the marks: what a tray
    /// had picked for them stops following anything, and what follows the
    /// choice is brought up to date.
    pub(super) fn picked_by_hand(&mut self, cx: &mut Context<Self>) {
        self.header.merge.row_touched = true;
        self.merge_choice_changed(cx);
    }

    /// Mark or unmark a row of a list that takes several picks.
    pub(super) fn toggle_dest_mark(&mut self, id: &str, cx: &mut Context<Self>) {
        if !self.header.multi || !self.picking() {
            return;
        }
        let header = &mut self.header;
        toggle_mark(header.dest.as_deref(), &mut header.parents, id);
        self.picked_by_hand(cx);
        cx.notify();
    }

    /// Space in the list: mark or unmark the current row.
    pub(super) fn mark_current(&mut self, cx: &mut Context<Self>) {
        if let Some(current) = self.current_dest(cx) {
            self.toggle_dest_mark(&current, cx);
        }
    }

    fn move_dest(&mut self, delta: isize, cx: &mut Context<Self>) {
        if !self.picking() {
            return;
        }
        let list = self.visible_dests(cx);
        if list.is_empty() {
            return;
        }
        let index = self
            .header
            .dest
            .as_ref()
            .and_then(|dest| list.iter().position(|id| id == dest));
        let next = match index {
            None if delta > 0 => 0,
            None => list.len() - 1,
            Some(index) => (index as isize + delta).clamp(0, list.len() as isize - 1) as usize,
        };
        self.header.dest = Some(list[next].clone());
        self.header
            .dest_scroll
            .scroll_to_item(next, gpui::ScrollStrategy::Center);
        self.picked_by_hand(cx);
        cx.notify();
    }

    /// Confirm the open tray. `command` is ⌘↵; plain ↵ only confirms the
    /// trays whose list is the whole decision.
    fn tray_submit(&mut self, command: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.header.acting {
            return;
        }
        match self.header.tray.clone() {
            Tray::Edit if command => self.save_description(window, cx),
            Tray::Converge if command => self.submit_convergence(true, window, cx),
            Tray::Confirm(confirm) if command => self.run_confirmed(confirm, window, cx),
            Tray::Rebase => self.submit_rebase(window, cx),
            Tray::Absorb if command => self.submit_absorb(window, cx),
            Tray::Merge => self.submit_merge(window, cx),
            Tray::Compare => {
                if let Some(dest) = self.current_dest(cx) {
                    self.set_compare(CompareMode::Change(dest), cx);
                    self.close_tray(window, cx);
                }
            }
            Tray::Split if command || self.header.split_dest == SplitDestination::Existing => {
                self.submit_split(window, cx)
            }
            _ => {}
        }
    }

    fn range_enabled(&self) -> bool {
        !self.header.acting
            && self.header.range.iter().all(|id| {
                find_node(&self.snapshot, id).is_some_and(|n| n.kind != NodeKind::Immutable)
            })
    }

    fn linear_range(&self) -> bool {
        self.header.range.windows(2).all(|pair| {
            find_node(&self.snapshot, &pair[0]).is_some_and(|node| {
                node.parent_count == 1 && node.parents.first() == Some(&pair[1])
            })
        })
    }

    pub(super) fn open_lane_plan(
        &mut self,
        rebase: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.header.range.is_empty() || !self.range_enabled() || (rebase && !self.linear_range())
        {
            self.app.update(cx, |m, cx| {
                m.set_error(
                    "Choose a mutable linear range in the graph to continue.",
                    cx,
                )
            });
            return;
        }
        if rebase {
            self.toggle_tray(Tray::Rebase, window, cx);
            if let Some(trunk) = self.snapshot.trunk_target.clone() {
                if find_node(&self.snapshot, &trunk).is_some()
                    && !self.header.range.contains(&trunk)
                {
                    self.header.parents = vec![trunk];
                    self.header.rebase_check = None;
                }
            }
        } else {
            self.toggle_tray(Tray::Confirm(Confirm::Abandon), window, cx);
        }
    }

    pub(super) fn range_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.header.range.is_empty() || !self.range_enabled() {
            return;
        }
        let tray = match key {
            "change.abandon" => Tray::Confirm(Confirm::Abandon),
            "change.parallelize" if self.linear_range() => Tray::Confirm(Confirm::Parallelize),
            "change.squash" if self.linear_range() => Tray::Confirm(Confirm::Squash),
            "change.rebase" if self.linear_range() => Tray::Rebase,
            _ => return,
        };
        self.toggle_tray(tray, window, cx);
        cx.stop_propagation();
    }

    fn run_confirmed(&mut self, confirm: Confirm, window: &mut Window, cx: &mut Context<Self>) {
        let op = self.op_id();
        let ids = self.header.sources(confirm).to_vec();
        self.mutate_node(window, cx, move |backend, path, _| match confirm {
            Confirm::Parallelize => backend.parallelize(path, &ids, Some(&op)),
            Confirm::Squash => backend.squash_changes(path, &ids, Some(&op)),
            Confirm::Abandon => backend.abandon_at_operation(path, &ids, Some(&op)),
        });
    }

    fn rebase_unchanged(&self, node: &GraphNode, dests: &[String]) -> bool {
        !self.header.rebase_mode.inserts()
            && rebase_changes_nothing(
                &self.snapshot,
                node,
                dests,
                self.header.rebase_mode == RebaseMode::Stack,
                &self.header.range,
            )
    }

    fn submit_rebase(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dests = self.chosen_dests(cx);
        if dests.is_empty()
            || self
                .header_node()
                .is_none_or(|n| self.rebase_unchanged(n, &dests))
        {
            return;
        }
        let op = self.op_id();
        let request = self.header.rebase_request(&dests);
        if request.mode.inserts() && !self.insertion_checked(&op, &request) {
            return;
        }
        self.mutate_node(window, cx, move |backend, path, _| {
            backend.rebase_at_operation(path, &request, Some(&op))
        });
    }

    fn split_ready(&self, summary: &split::SplitSummary, cx: &App) -> bool {
        let dest = self.current_dest(cx);
        selection_ready(
            summary,
            (self.header.split_dest == SplitDestination::Existing).then_some(dest.as_deref()),
        )
    }

    pub(super) fn open_review_split(
        &mut self,
        picks: Selection,
        status: Rc<jiji_core::review::Status>,
        document: std::sync::Arc<jiji_core::review::Document>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.split_diff().is_none() {
            return;
        }
        self.toggle_tray(Tray::Split, window, cx);
        self.header.split_dest = SplitDestination::Stack;
        self.header.split = Rc::new(picks);
        self.header.review_plan = Some((status, document));
        cx.notify();
    }

    pub(super) fn submit_split(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(diff), Some(node)) = (self.split_diff(), self.header_node()) else {
            return;
        };
        let summary = split_summary(diff, &self.header.split);
        if !self.split_ready(&summary, cx) {
            return;
        }
        let source = node.commit_id.clone();
        let mut selection = split_payload(&diff.files, &self.header.split);
        // A reviewed selection can include hunks on a page that was never
        // opened. The pinned review carries their exact split coordinates.
        if let Some((review, _)) = &self.header.review_plan {
            for file in &mut selection {
                if !file.hunks.as_ref().is_some_and(|h| h.is_empty()) {
                    continue;
                }
                let Some(split::SplitPick::Hunks(picks)) = self.header.split.get(&file.path) else {
                    return;
                };
                let Some(mark) = review.files.iter().find(|f| f.path == file.path) else {
                    return;
                };
                let Some(hunks) = picks
                    .iter()
                    .map(|(&index, pick)| {
                        let mut range = mark.hunks.get(index)?.range.clone();
                        if let split::HunkPick::Lines(lines) = pick {
                            range.lines = Some(lines.iter().copied().collect());
                        }
                        Some(range)
                    })
                    .collect::<Option<Vec<_>>>()
                else {
                    return;
                };
                file.hunks = Some(hunks);
            }
        }
        let dest = self
            .current_dest(cx)
            .and_then(|id| find_node(&self.snapshot, &id))
            .filter(|_| self.header.split_dest == SplitDestination::Existing)
            .map(|n| n.commit_id.clone());
        let description = self.header.split_desc.read(cx).text().to_owned();
        let sibling = self.header.split_dest == SplitDestination::Sibling;
        let op = self.op_id();
        let plan = self.header.review_plan.as_ref().map(|(status, doc)| {
            (
                jiji_core::review::ReviewStore::new(self.app.read(cx).review_dir()),
                status.version,
                doc.clone(),
                status.commit_id.clone(),
            )
        });
        self.mutate_node(window, cx, move |backend, path, _| {
            let apply = |id: &str| match &dest {
                Some(dest) => backend.squash_into(path, id, &selection, dest),
                None if sibling => {
                    backend.split_siblings(path, id, &selection, &description, Some(&op))
                }
                None => backend.split_change(path, id, &selection, &description),
            };
            if let Some((store, version, doc, id)) = &plan {
                store.with_version(doc, *version, || apply(id))
            } else {
                apply(&source)
            }
        });
    }

    fn submit_create_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = self.header.bookmark_name.read(cx).text().trim().to_owned();
        if name.is_empty() {
            return;
        }
        self.mutate_node(window, cx, move |backend, path, id| {
            backend.create_bookmark(path, &name, id)
        });
    }

    fn submit_rename_bookmark(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Tray::Manage(name) = self.header.tray.clone() else {
            return;
        };
        let next = self.header.rename.read(cx).text().trim().to_owned();
        if next.is_empty() || next == name {
            return;
        }
        self.mutate_node(window, cx, move |backend, path, _| {
            backend.rename_bookmark(path, &name, &next)
        });
    }

    pub(super) fn on_header_input(
        &mut self,
        which: usize,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if *event == InputEvent::Submit {
            match which {
                0 => self.save_description(window, cx),
                1 => self.submit_create_bookmark(window, cx),
                2 => self.submit_rename_bookmark(window, cx),
                3 => self.tray_submit(false, window, cx),
                _ => self.tray_submit(true, window, cx),
            }
        }
        match (which, event) {
            (3, InputEvent::Change) => self.filter_changed(cx),
            // Typed in, or cleared: the description is the user's now.
            (5, InputEvent::Change) => self.header.merge.description_touched = true,
            _ => {}
        }
        cx.notify();
    }

    /// Intents the header owns. Returns the intent back when it is not
    /// one of them.
    pub(super) fn take_header_intent(
        &mut self,
        intent: UiIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(node) = self.header_node() else {
            return;
        };
        let avail = action_availability(&self.snapshot, node);
        let id = node.id.clone();
        match intent {
            UiIntent::UseDescription { commit, text } if avail.describe => {
                if !commit.starts_with(&node.commit_id) || self.header.acting {
                    self.app.update(cx, |model, cx| {
                        model.set_error("The change moved. Generate a new suggestion.", cx)
                    });
                    return;
                }
                if self.header.tray != Tray::Edit {
                    self.open_editor(window, cx);
                }
                self.header.suggested_commit = Some(commit);
                self.header.editor.update(cx, |editor, cx| {
                    editor.replace_all(&text, cx);
                    editor.focus(window, cx);
                });
                self.header.error = None;
                cx.notify();
            }
            UiIntent::Describe if avail.describe && self.header.tray != Tray::Edit => {
                self.open_editor(window, cx)
            }
            UiIntent::Bookmark if self.header.tray != Tray::Bookmark => {
                self.toggle_tray(Tray::Bookmark, window, cx)
            }
            UiIntent::Rebase if avail.rebase && self.header.tray != Tray::Rebase => {
                self.toggle_tray(Tray::Rebase, window, cx)
            }
            UiIntent::Merge if can_merge(node) && self.header.tray != Tray::Merge => {
                self.toggle_tray(Tray::Merge, window, cx)
            }
            UiIntent::Split { into, pick } if avail.split => {
                if self.header.acting
                    || pick.as_ref().is_some_and(|p| p.commit_id != node.commit_id)
                {
                    return;
                }
                if self.header.tray != Tray::Split {
                    self.toggle_tray(Tray::Split, window, cx);
                }
                self.header.split_dest = if into {
                    SplitDestination::Existing
                } else {
                    SplitDestination::Stack
                };
                if let Some(pick) = pick {
                    if pick.part.checked(self.header.split.get(&pick.path)) != Some(true) {
                        if pick.part == split::Part::File {
                            split::toggle_file(Rc::make_mut(&mut self.header.split), &pick.path);
                        } else if let Some(i) = self
                            .split_diff()
                            .and_then(|diff| diff.files.iter().position(|f| f.path == pick.path))
                        {
                            self.pick_part(i, pick.part, cx);
                        }
                    }
                }
                if into {
                    self.focus_filter_or_list(window, cx);
                }
                cx.notify();
            }
            UiIntent::Absorb if avail.split && self.header.tray != Tray::Absorb => {
                self.toggle_tray(Tray::Absorb, window, cx);
                self.check_absorb(id, cx);
            }
            UiIntent::Squash
                if avail.squash && self.header.tray != Tray::Confirm(Confirm::Squash) =>
            {
                self.toggle_tray(Tray::Confirm(Confirm::Squash), window, cx)
            }
            UiIntent::Abandon
                if avail.abandon && self.header.tray != Tray::Confirm(Confirm::Abandon) =>
            {
                self.toggle_tray(Tray::Confirm(Confirm::Abandon), window, cx)
            }
            UiIntent::Compare(None) if self.header.tray != Tray::Compare => {
                self.toggle_tray(Tray::Compare, window, cx)
            }
            UiIntent::Evolog => self
                .app
                .update(cx, |model, cx| model.open_evolution(id, cx)),
            _ => {}
        }
        cx.notify();
    }

    /// The rows a pending rewrite would touch, and the picked (or
    /// hovered) destinations — what the graph washes while a plan panel is
    /// scrubbing. A merge has several destinations, its parents, and
    /// touches no row: nothing moves.
    pub(super) fn rewrite_preview(&self) -> Option<(HashSet<String>, Vec<String>)> {
        let node = self.header_node()?;
        let with_descendants = |id: &str| -> Vec<String> {
            std::iter::once(id.to_owned())
                .chain(
                    descendants_of(&self.snapshot, id)
                        .into_iter()
                        .map(|d| d.id.clone()),
                )
                .collect()
        };
        let header = &self.header;
        let picked = || header.dest_hover.clone().or(header.dest.clone());
        let one = |dest: Option<String>| dest.into_iter().collect::<Vec<_>>();
        match &header.tray {
            Tray::Rebase => {
                let moving = if header.rebase_mode != RebaseMode::Stack {
                    header.selection().to_vec()
                } else {
                    with_descendants(&node.id)
                };
                // Every marked destination, and the row a click would
                // choose or add.
                let mut onto = if header.parents.is_empty() {
                    one(picked())
                } else {
                    header.parents.clone()
                };
                onto.extend(header.dest_hover.clone().filter(|id| !onto.contains(id)));
                Some((moving.into_iter().collect(), onto))
            }
            Tray::Merge => {
                // The first parent too, where it is not the selected row:
                // a working copy that stands for its parent.
                let mut parents: Vec<String> = header
                    .merge
                    .first
                    .iter()
                    .filter(|first| **first != node.id)
                    .map(String::as_str)
                    .chain(chosen(header.dest.as_deref(), &header.parents))
                    .map(str::to_owned)
                    .collect();
                parents.extend(header.dest_hover.clone().filter(|id| !parents.contains(id)));
                Some((HashSet::new(), parents))
            }
            // For a range, node is already its oldest change and target.
            Tray::Confirm(Confirm::Squash) if header.range.is_empty() => {
                let parent = match node.parents.as_slice() {
                    [only] => find_node(&self.snapshot, only)?,
                    _ => return None,
                };
                Some((with_descendants(&parent.id).into_iter().collect(), Vec::new()))
            }
            Tray::Confirm(_) | Tray::Absorb => {
                let targets = self
                    .absorb_preview()
                    .map(|plan| plan.targets.iter().map(|t| t.id.clone()).collect())
                    .unwrap_or_default();
                Some((with_descendants(&node.id).into_iter().collect(), targets))
            }
            Tray::Split => {
                let mut ids = with_descendants(&node.id);
                let dest = (header.split_dest == SplitDestination::Existing)
                    .then(picked)
                    .flatten();
                if let Some(dest) = &dest {
                    ids.extend(with_descendants(dest));
                }
                Some((ids.into_iter().collect(), one(dest)))
            }
            _ => None,
        }
    }

    fn rerun_ci(&mut self, number: u64, cx: &mut Context<Self>) {
        if self.header.rerun.as_ref().is_some_and(|(_, busy, _)| *busy) {
            return;
        }
        let Some(path) = self.app.read(cx).repo_path() else {
            return;
        };
        self.header.rerun = Some((number, true, None));
        cx.notify();
        let asked = self
            .app
            .read(cx)
            .bg(cx, move |host| host.rerun_failed_ci(&path, number));
        cx.spawn(async move |this, cx| {
            let result = asked.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(report) => {
                        let mut parts = Vec::new();
                        if !report.rerun.is_empty() {
                            parts.push(format!(
                                "Re-running failed jobs in {}.",
                                report.rerun.join(", ")
                            ));
                        }
                        if !report.refused.is_empty() {
                            parts.push(format!("GitHub refused: {}.", report.refused.join("; ")));
                        }
                        let note = if parts.is_empty() {
                            "No failed GitHub Actions runs on this PR's head — the failing \
                             check may come from another CI system."
                                .to_owned()
                        } else {
                            parts.join(" ")
                        };
                        this.header.rerun = Some((number, false, Some(note)));
                        this.app.update(cx, |model, cx| model.refresh_forge_prs(cx));
                    }
                    Err(error) => {
                        this.header.rerun = None;
                        this.app
                            .update(cx, |model, cx| model.set_error(error.message, cx));
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle_copy_action(&mut self, choice: CopyAction, cx: &mut Context<Self>) {
        let next = (choice, self.op_id());
        self.header.diverge_confirm =
            (self.header.diverge_confirm.as_ref() != Some(&next)).then_some(next);
        self.header.diverge_error = None;
        cx.notify();
    }

    fn resolve_copy(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use jiji_core::snapshot::MetadataEdit;
        if self.header.acting {
            return;
        }
        let (Some(node), Some((choice, op))) =
            (self.header_node(), self.header.diverge_confirm.clone())
        else {
            return;
        };
        let (kept_id, kept_change) = (node.id.clone(), node.change_id.clone());
        let commit = node.commit_id.clone();
        let repo = self.snapshot.repo_path.clone();
        let separate = choice == CopyAction::Separate;
        let task = self.app.update(cx, |model, cx| {
            model.mutate(cx, move |backend, path| match choice {
                CopyAction::Separate => backend.edit_metadata(
                    path,
                    &commit,
                    MetadataEdit::SeparateCopy { operation: &op },
                ),
                CopyAction::Abandon(sibling) => {
                    backend.abandon_at_operation(path, &[sibling], Some(&op))
                }
            })
        });
        self.header.acting = true;
        self.header.diverge_error = None;
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, _, cx| {
                this.header.acting = false;
                if this.snapshot.repo_path != repo {
                    return;
                }
                this.header.diverge_confirm = None;
                match result {
                    Ok(_) if separate => {}
                    Ok(_) => {
                        // The survivor may go back to its change id once it
                        // is the only copy.
                        this.app.update(cx, |model, cx| {
                            let survivor = model.snapshot().and_then(|snapshot| {
                                find_node(snapshot, &kept_id)
                                    .or_else(|| find_node(snapshot, &kept_change))
                                    .map(|node| node.id.clone())
                            });
                            if let Some(id) = survivor {
                                model.jump_to_change(&id, cx);
                            }
                        });
                    }
                    Err(error) => this.header.diverge_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn jump_to(&mut self, id: String, cx: &mut Context<Self>) {
        self.app
            .update(cx, |model, cx| model.jump_to_change(&id, cx));
    }

    pub(super) fn render_change_header(
        &mut self,
        node_id: &str,
        tree: FileTree,
        find: Option<AnyElement>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let snapshot = self.snapshot.clone();
        let Some(node) = find_node(&snapshot, node_id) else {
            return div().into_any_element();
        };
        let editing = self.header.tray == Tray::Edit;
        let ranged = !self.header.range.is_empty();
        let mut header = v_flex()
            .flex_shrink_0()
            .border_b_1()
            .border_color(t.border2);
        if !ranged {
            let avail = action_availability(&snapshot, node);
            header = header.child(self.render_title_bar(node, &avail, window, cx));
        }
        if let Some(find) = find {
            header = header.child(self.render_find_row(&snapshot, node, tree, find, window, cx));
        } else if ranged {
            header = header.child(self.render_range_bar(tree, window, cx));
        } else {
            header = header.child(self.render_meta_bar(&snapshot, node, tree, window, cx));
        }
        if self.header.tray == Tray::None {
            if let Some(error) = &self.header.error {
                header = header.child(
                    div()
                        .id("header-error")
                        .alert(error.clone())
                        .px(px(16.))
                        .py(px(8.))
                        .border_t_1()
                        .border_color(t.border2)
                        .text_size(px(TEXT_S))
                        .text_color(t.danger)
                        .bg(Theme::fade(t.danger, 0.07))
                        .child(error.clone()),
                );
            }
        }
        if editing {
            let editor = self.render_editor(window, cx);
            header = header.child(unfold("unfold-editor", editor, window));
        }
        let body = node
            .description
            .split_once('\n')
            .map(|(_, rest)| rest.trim())
            .filter(|rest| !rest.is_empty());
        if let (true, Some(body), false) = (
            self.header.body_open,
            body,
            editing || self.header.tray == Tray::Split,
        ) {
            header = header.child(
                div()
                    .id("description-body")
                    .px(px(16.))
                    .pt(px(8.))
                    .pb(px(12.))
                    .max_h(px(200.))
                    .scroll_y()
                    .border_t_1()
                    .border_color(t.border2)
                    .text_size(px(TEXT_M))
                    .line_height(gpui::relative(1.55))
                    .text_color(t.text2)
                    .debug_selector(|| "description-body".into())
                    .child(selectable("body", body.to_owned()).wrap()),
            );
        }
        if !ranged && node.is_divergent && self.header.tray != Tray::Converge {
            header = header.children(self.render_divergence(&snapshot, node, cx));
        }
        if let (false, Some(note)) = (ranged, self.compare_note(&snapshot, node)) {
            header = header.child(
                div()
                    .px(px(16.))
                    .py(px(5.))
                    .border_t_1()
                    .border_color(t.border2)
                    .text_size(px(TEXT_S))
                    .text_color(t.text3)
                    .child(note),
            );
        }
        let tray = match self.header.tray.clone() {
            Tray::Converge => Some(self.render_convergence(node, window, cx)),
            Tray::Compare => Some(self.render_compare_tray(&snapshot, node, window, cx)),
            Tray::Confirm(confirm) => self.render_confirm_tray(&snapshot, node, confirm, cx),
            Tray::Rebase => Some(self.render_rebase_tray(&snapshot, node, window, cx)),
            Tray::Absorb => Some(self.render_absorb_tray(node, cx)),
            Tray::Merge => self.render_merge_tray(&snapshot, window, cx),
            Tray::Split => Some(self.render_split_tray(&snapshot, node, window, cx)),
            Tray::Bookmark => Some(self.render_bookmark_tray(&snapshot, node, window, cx)),
            Tray::Manage(name) => self.render_manage_tray(&snapshot, node, &name, window, cx),
            Tray::None | Tray::Edit => None,
        };
        // Each tray unfolds as it opens, the next one too.
        let key = gpui::SharedString::from(format!("unfold-{:?}", self.header.tray));
        header
            .children(tray.map(|tray| unfold(key, tray, window)))
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use crate::app::{AppModel, Section, UiIntent};
    use crate::shell::Shell;

    const DRAFT: &str = "Typed, then left unsaved";

    /// The app on a planted repo, with the working copy's describe editor
    /// open and `DRAFT` typed over whatever it held.
    fn editing(
        name: &str,
        cx: &mut TestAppContext,
    ) -> (
        gpui::Entity<AppModel>,
        gpui::WindowHandle<Shell>,
        crate::testing::Scratch,
    ) {
        let dir = crate::testing::scratch(name);
        let model = crate::testing::install(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(&dir.join("repo"));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        open_editor(&model, cx);
        cx.simulate_keystrokes(window.into(), "cmd-a");
        cx.simulate_input(window.into(), DRAFT);
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
        (model, window, dir)
    }

    /// Open the describe editor the way the command palette does.
    fn open_editor(model: &gpui::Entity<AppModel>, cx: &mut TestAppContext) {
        model.update(cx, |model, cx| model.send_intent(UiIntent::Describe, cx));
        cx.run_until_parked();
    }

    /// What the describe editor holds, while it is open.
    fn editor_text(window: gpui::WindowHandle<Shell>, cx: &mut TestAppContext) -> Option<String> {
        window
            .update(cx, |shell, _, cx| {
                let workbench = shell.section::<crate::views::workbench::WorkbenchView>()?;
                let header = &workbench.read(cx).header;
                (header.tray == super::Tray::Edit).then(|| header.editor.read(cx).text().to_owned())
            })
            .unwrap()
    }

    /// Press and release `button` `count` times at `at`, the platform's way:
    /// the second press of a double-click is counted twice.
    fn clicks(
        cx: &mut gpui::VisualTestContext,
        at: gpui::Point<gpui::Pixels>,
        count: usize,
        button: gpui::MouseButton,
    ) {
        for n in 1..=count {
            cx.simulate_event(gpui::MouseDownEvent {
                button,
                position: at,
                modifiers: gpui::Modifiers::none(),
                click_count: n,
                first_mouse: false,
            });
            cx.simulate_event(gpui::MouseUpEvent {
                button,
                position: at,
                modifiers: gpui::Modifiers::none(),
                click_count: n,
            });
        }
        cx.run_until_parked();
    }

    /// Choose an Edit menu item, as the menu bar does: only when it is on
    /// offer to the key window's focus.
    fn choose(action: &dyn gpui::Action, cx: &mut gpui::VisualTestContext) -> bool {
        cx.cx.update(|cx| {
            let offered = cx.is_action_available(action);
            if offered {
                cx.dispatch_action(action);
            }
            offered
        })
    }

    fn copied(cx: &mut gpui::VisualTestContext) -> Option<String> {
        cx.read_from_clipboard().and_then(|item| item.text())
    }

    #[gpui::test]
    fn the_header_s_words_are_selected_and_copied_without_an_editor(cx: &mut TestAppContext) {
        use crate::ui::input::{Copy, SelectAll};
        use gpui::MouseButton::{Left, Right};

        let dir = crate::testing::scratch("select-header");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let mut snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        // Trunk's change is immutable: there is no editor to copy from.
        let trunk = snapshot
            .nodes
            .iter_mut()
            .find(|node| node.id == "uvkmrtpz")
            .unwrap();
        trunk.description =
            "release: cut 0.41 changelog\n\nShips the graph rewrite.\nNotes in CHANGELOG.md."
                .into();
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        model.update(cx, |model, cx| {
            model.select_node(Some("uvkmrtpz".into()), cx)
        });
        cx.run_until_parked();
        let workbench = window
            .update(cx, |shell, _, _| {
                shell.section::<crate::views::workbench::WorkbenchView>()
            })
            .unwrap()
            .unwrap();
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.update(|window, _| window.activate_window());
        let at = |selector: &'static str, cx: &mut gpui::VisualTestContext| {
            cx.debug_bounds(selector)
                .unwrap_or_else(|| panic!("{selector} is on screen"))
                .center()
        };

        // The title: a click gives it the keys with nothing to copy yet; a
        // double-click takes a word, a triple-click the line.
        let bounds = cx
            .debug_bounds("change-title")
            .expect("the title is on screen");
        let title = gpui::point(bounds.right() - gpui::px(3.), bounds.center().y);
        clicks(&mut cx, title, 1, Left);
        assert!(!choose(&Copy, &mut cx));
        clicks(&mut cx, title, 2, Left);
        cx.simulate_keystrokes("cmd-c");
        assert_eq!(copied(&mut cx).as_deref(), Some("changelog"));
        clicks(&mut cx, title, 3, Left);
        assert!(choose(&Copy, &mut cx));
        assert_eq!(
            copied(&mut cx).as_deref(),
            Some("release: cut 0.41 changelog")
        );

        // The ids, whole.
        for (selector, id) in [("change-id", "uvkmrtpz"), ("commit-id", "e7c41a9f")] {
            let place = at(selector, &mut cx);
            clicks(&mut cx, place, 1, Left);
            assert!(choose(&SelectAll, &mut cx));
            assert!(choose(&Copy, &mut cx));
            assert_eq!(copied(&mut cx).as_deref(), Some(id));
        }

        // A line of the body, through the context menu: reading text
        // offers Copy and Select All, nothing that would change it.
        workbench.update(&mut cx, |view, cx| {
            view.header.body_open = true;
            cx.notify();
        });
        cx.run_until_parked();
        let body = at("description-body", &mut cx);
        clicks(&mut cx, body, 3, Left);
        clicks(&mut cx, body, 1, Right);
        let offered: Vec<_> = model.read_with(&cx, |model, _| {
            let menu = model.menu.as_ref().expect("the menu is open");
            menu.sections
                .iter()
                .flatten()
                .map(|item| (item.id, item.disabled))
                .collect()
        });
        assert_eq!(offered, [("edit.copy", false), ("edit.selectAll", false)]);
        cx.simulate_keystrokes("down enter");
        let line = copied(&mut cx).expect("the menu's Copy copied");
        assert!(
            ["Ships the graph rewrite.", "Notes in CHANGELOG.md."].contains(&line.as_str()),
            "{line}"
        );

        // Part of the squash preview.
        model.update(&mut cx, |model, cx| {
            model.select_node(Some("lwnouzpy".into()), cx);
            model.send_intent(crate::app::UiIntent::Squash, cx);
        });
        cx.run_until_parked();
        let combined = workbench.read_with(&cx, |view, _| {
            let snapshot = &view.snapshot;
            let node = crate::logic::inspect::find_node(snapshot, "lwnouzpy").unwrap();
            let parent = crate::logic::inspect::find_node(snapshot, &node.parents[0]).unwrap();
            jiji_core::snapshot::squash_description([
                parent.description.as_str(),
                &node.description,
            ])
        });
        // Its first line: the parent's summary.
        let bounds = cx
            .debug_bounds("squash-description")
            .expect("the preview is on screen");
        let preview = gpui::point(bounds.left() + gpui::px(40.), bounds.top() + gpui::px(14.));
        clicks(&mut cx, preview, 3, Left);
        cx.simulate_keystrokes("cmd-c");
        let part = copied(&mut cx).expect("the preview copied");
        assert!(
            !part.is_empty() && part.len() < combined.len() && combined.contains(&part),
            "{part:?} of {combined:?}"
        );
    }

    /// Drag the grip on `field`'s bottom edge by `dy`.
    fn drag_grip(cx: &mut gpui::VisualTestContext, field: &'static str, dy: f32) {
        use gpui::{px, Modifiers, MouseButton};
        let bounds = cx
            .debug_bounds(field)
            .unwrap_or_else(|| panic!("{field} is on screen"));
        let from = gpui::point(bounds.right() - px(40.), bounds.bottom());
        let to = gpui::point(from.x, from.y + px(dy));
        cx.simulate_mouse_move(from, None, Modifiers::none());
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::none());
        cx.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::none());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::none());
        cx.run_until_parked();
    }

    fn height(cx: &mut gpui::VisualTestContext, field: &'static str) -> f32 {
        cx.debug_bounds(field)
            .unwrap_or_else(|| panic!("{field} is on screen"))
            .size
            .height
            .into()
    }

    #[gpui::test]
    fn both_description_editors_are_resized_by_hand_and_the_draft_stays(cx: &mut TestAppContext) {
        // The mock backend, for a working copy whose diff can be split.
        let dir = crate::testing::scratch("resize-editors");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        open_editor(&model, cx);
        cx.simulate_keystrokes(window.into(), "cmd-a");
        cx.simulate_input(window.into(), DRAFT);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        let field = "describe-field";
        // Four rows of twenty points to start, the text's own.
        let auto = height(&mut cx, field);

        // Three rows taller by the grip, then two shorter.
        drag_grip(&mut cx, field, 61.);
        assert_eq!(height(&mut cx, field), auto + 60.);
        drag_grip(&mut cx, field, -39.);
        assert_eq!(height(&mut cx, field), auto + 20.);
        assert_eq!(editor_text(window, &mut cx).as_deref(), Some(DRAFT));

        // From the keyboard: Tab leaves the editor for its grip, ↓ adds a
        // row, Home goes to the fewest. The draft is still the draft.
        crate::testing::press(window.into(), "tab down", &mut cx);
        assert_eq!(height(&mut cx, field), auto + 40.);
        crate::testing::press(window.into(), "home", &mut cx);
        assert_eq!(height(&mut cx, field), auto);
        crate::testing::press(window.into(), "end", &mut cx);
        assert!(height(&mut cx, field) > auto + 100.);
        assert_eq!(editor_text(window, &mut cx).as_deref(), Some(DRAFT));

        // A double-click on the grip gives the height back to the text.
        let bounds = cx.debug_bounds(field).unwrap();
        let on_grip = gpui::point(bounds.right() - gpui::px(40.), bounds.bottom());
        cx.simulate_click(on_grip, gpui::Modifiers::none());
        cx.simulate_event(gpui::MouseDownEvent {
            button: gpui::MouseButton::Left,
            position: on_grip,
            modifiers: gpui::Modifiers::none(),
            click_count: 2,
            first_mouse: false,
        });
        cx.simulate_event(gpui::MouseUpEvent {
            button: gpui::MouseButton::Left,
            position: on_grip,
            modifiers: gpui::Modifiers::none(),
            click_count: 2,
        });
        cx.run_until_parked();
        assert_eq!(height(&mut cx, field), auto);

        // A height set by hand lasts while the tray is open: the next
        // opening starts from the text's own.
        drag_grip(&mut cx, field, 41.);
        assert_eq!(height(&mut cx, field), auto + 40.);
        cx.simulate_keystrokes("escape");
        open_editor(&model, &mut cx);
        assert_eq!(height(&mut cx, field), auto);

        // The split's description field, the same way.
        cx.simulate_keystrokes("escape");
        model.update(&mut cx, |model, cx| {
            model.send_intent(
                UiIntent::Split {
                    into: false,
                    pick: None,
                },
                cx,
            )
        });
        cx.run_until_parked();
        let field = "split-description-field";
        let auto = height(&mut cx, field);
        drag_grip(&mut cx, field, 37.);
        assert_eq!(height(&mut cx, field), auto + 36.);
        drag_grip(&mut cx, field, -19.);
        assert_eq!(height(&mut cx, field), auto + 18.);
    }

    #[gpui::test]
    fn a_tray_unfolds_as_it_opens_and_goes_at_once(cx: &mut TestAppContext) {
        use std::time::Duration;

        let dir = crate::testing::scratch("unfold-tray");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        let fold = |cx: &mut gpui::VisualTestContext| {
            cx.debug_bounds("unfold")
                .map(|bounds| f32::from(bounds.size.height))
        };
        let frame = |ms: u64, cx: &mut gpui::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(ms));
            cx.update(|window, cx| window.simulate_next_frame(cx));
            cx.run_until_parked();
        };
        let squash = |cx: &mut gpui::VisualTestContext| {
            model.update(cx, |model, cx| model.send_intent(UiIntent::Squash, cx));
            cx.run_until_parked();
        };

        cx.update(|_, cx| cx.set_reduce_motion(false));
        squash(&mut cx);
        // It opens from nothing, unfolds, and settles at its own height.
        assert_eq!(fold(&mut cx), Some(0.));
        frame(16, &mut cx);
        frame(34, &mut cx);
        let partway = fold(&mut cx).unwrap();
        frame(80, &mut cx);
        let open = fold(&mut cx).unwrap();
        assert!(0. < partway && partway < open, "{partway} of {open}");
        // Once open, nothing asks for frames.
        let asked = cx.update(|window, cx| window.simulate_next_frame(cx));
        assert_eq!(asked, 0, "an open tray keeps asking for frames");

        // Closing is instant.
        cx.simulate_keystrokes("escape");
        assert_eq!(fold(&mut cx), None);

        // Under Reduce Motion it is open on the frame it opens on.
        cx.update(|_, cx| cx.set_reduce_motion(true));
        squash(&mut cx);
        assert_eq!(fold(&mut cx), Some(open));
    }

    #[gpui::test]
    fn only_the_describe_editor_is_spell_checked(cx: &mut TestAppContext) {
        let (_model, window, _dir) = editing("spell-checked", cx);
        window
            .update(cx, |shell, _, cx| {
                let workbench = shell
                    .section::<crate::views::workbench::WorkbenchView>()
                    .unwrap();
                let header = &workbench.read(cx).header;
                let checked: Vec<bool> = header
                    .inputs()
                    .iter()
                    .map(|input| input.read(cx).is_spell_checked())
                    .collect();
                // The description; not a bookmark's name, a filter, the
                // split's carved-off description, which the old app left
                // unchecked too, or a merge's, which is filled in for the
                // user in git's own words.
                assert_eq!(checked, [true, false, false, false, false, false]);
            })
            .unwrap();
    }

    #[gpui::test]
    fn an_unsaved_description_survives_a_visit_to_another_section(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing("draft-section", cx);

        // ⌘5 replaces the workbench with Operations: the editor goes with
        // the view it lived in.
        cx.simulate_keystrokes(window.into(), "cmd-5");
        model.read_with(cx, |model, _| {
            assert_eq!(model.section(), Section::Operations)
        });
        cx.simulate_keystrokes(window.into(), "cmd-1");
        assert_eq!(editor_text(window, cx), None);

        open_editor(&model, cx);
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
    }

    #[gpui::test]
    fn an_unsaved_description_survives_a_visit_to_another_tab(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing("draft-tab", cx);

        cx.simulate_keystrokes(window.into(), "cmd-t");
        model.read_with(cx, |model, _| assert_eq!(model.tabs.len(), 2));
        cx.simulate_keystrokes(window.into(), "ctrl-tab");
        assert_eq!(editor_text(window, cx), None);

        open_editor(&model, cx);
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
    }

    // ── Ported from the Tauri app's ChangeHeader.test.ts ──

    /// `editing` over the mock backend, so a save describes the change for
    /// real. The working copy, `ktpqsmxw`, starts undescribed.
    fn editing_mock(
        name: &str,
        cx: &mut TestAppContext,
    ) -> (
        gpui::Entity<AppModel>,
        gpui::WindowHandle<Shell>,
        crate::testing::Scratch,
    ) {
        let dir = crate::testing::scratch(name);
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        open_editor(&model, cx);
        cx.simulate_keystrokes(window.into(), "cmd-a");
        cx.simulate_input(window.into(), DRAFT);
        (model, window, dir)
    }

    fn header_of<T>(
        window: gpui::WindowHandle<Shell>,
        cx: &mut TestAppContext,
        read: impl FnOnce(&super::HeaderState) -> T,
    ) -> T {
        window
            .update(cx, |shell, _, cx| {
                let workbench = shell
                    .section::<crate::views::workbench::WorkbenchView>()
                    .unwrap();
                read(&workbench.read(cx).header)
            })
            .unwrap()
    }

    fn workbench_do(
        window: gpui::WindowHandle<Shell>,
        cx: &mut TestAppContext,
        act: impl FnOnce(
            &mut crate::views::workbench::WorkbenchView,
            &mut gpui::Window,
            &mut gpui::Context<crate::views::workbench::WorkbenchView>,
        ),
    ) {
        window
            .update(cx, |shell, window, cx| {
                let workbench = shell
                    .section::<crate::views::workbench::WorkbenchView>()
                    .unwrap();
                workbench.update(cx, |view, cx| act(view, window, cx));
            })
            .unwrap();
        cx.run_until_parked();
    }

    /// The draft the header's pencil would offer for a change now.
    fn kept(model: &gpui::Entity<AppModel>, id: &str, cx: &mut TestAppContext) -> Option<String> {
        model.read_with(cx, |model, _| {
            let snapshot = model.snapshot().unwrap();
            let node = snapshot.nodes.iter().find(|node| node.id == id).unwrap();
            model
                .draft_for(&snapshot.repo_path, id, &node.description)
                .map(|draft| draft.text.clone())
        })
    }

    const WC: &str = "ktpqsmxw";

    #[gpui::test]
    fn esc_keeps_an_unsaved_draft_and_reopening_restores_it(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing_mock("draft-esc", cx);
        cx.simulate_keystrokes(window.into(), "escape");
        assert_eq!(editor_text(window, cx), None);
        assert_eq!(kept(&model, WC, cx).as_deref(), Some(DRAFT));
        open_editor(&model, cx);
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
        assert!(header_of(window, cx, |header| header.draft_restored));
    }

    #[gpui::test]
    fn a_draft_stays_with_its_change_while_another_is_selected(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing_mock("draft-selection", cx);
        model.update(cx, |model, cx| {
            model.select_node(Some("mvkortsq".into()), cx)
        });
        cx.run_until_parked();
        assert_eq!(editor_text(window, cx), None);
        assert_eq!(kept(&model, "mvkortsq", cx), None);
        model.update(cx, |model, cx| model.select_node(Some(WC.into()), cx));
        cx.run_until_parked();
        open_editor(&model, cx);
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
    }

    #[gpui::test]
    fn a_saved_description_leaves_no_draft(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing_mock("draft-saved", cx);
        workbench_do(window, cx, |view, window, cx| {
            view.save_description(window, cx)
        });
        assert_eq!(editor_text(window, cx), None);
        assert_eq!(kept(&model, WC, cx), None);
        // Reopened, it holds the description as saved, not a draft.
        open_editor(&model, cx);
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
        assert!(!header_of(window, cx, |header| header.draft_restored));
    }

    #[gpui::test]
    fn saving_after_a_concurrent_description_edit_keeps_the_draft_open(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing_mock("draft-race", cx);
        model.read_with(cx, |model, _| {
            let path = std::path::Path::new(&model.snapshot().unwrap().repo_path);
            model
                .host
                .backend()
                .describe(path, WC, "From the CLI")
                .unwrap();
        });
        workbench_do(window, cx, |view, window, cx| {
            view.save_description(window, cx)
        });
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
        assert!(header_of(window, cx, |header| header.error.is_some()));
    }

    #[gpui::test]
    fn a_draft_is_never_offered_over_a_description_changed_elsewhere(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing_mock("draft-elsewhere", cx);
        cx.simulate_keystrokes(window.into(), "escape");
        // `jj describe` in a terminal, and the watcher's refresh.
        let next = model.read_with(cx, |model, _| {
            let path = std::path::Path::new(&model.snapshot().unwrap().repo_path).to_owned();
            let backend = model.host.backend();
            backend
                .describe(&path, WC, "Described from the CLI")
                .unwrap();
            backend.open(&path).unwrap()
        });
        model.update(cx, |model, cx| {
            model.apply_snapshot(std::sync::Arc::new(next), cx)
        });
        cx.run_until_parked();
        assert_eq!(kept(&model, WC, cx), None);
        open_editor(&model, cx);
        assert_eq!(
            editor_text(window, cx).as_deref(),
            Some("Described from the CLI")
        );
    }

    #[gpui::test]
    fn discarding_a_restored_draft_goes_back_to_the_description(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing_mock("draft-discard", cx);
        cx.simulate_keystrokes(window.into(), "escape");
        open_editor(&model, cx);
        workbench_do(window, cx, |view, window, cx| {
            view.discard_editor_draft(window, cx)
        });
        assert_eq!(editor_text(window, cx).as_deref(), Some(""));
        cx.simulate_keystrokes(window.into(), "escape");
        assert_eq!(kept(&model, WC, cx), None);
    }

    #[gpui::test]
    fn the_editor_stays_open_with_its_text_through_a_refresh(cx: &mut TestAppContext) {
        let (model, window, _dir) = editing_mock("draft-refresh", cx);
        // A watcher tick republishes the same change as a new snapshot.
        let again = model.read_with(cx, |model, _| (*model.snapshot().unwrap().clone()).clone());
        model.update(cx, |model, cx| {
            model.apply_snapshot(std::sync::Arc::new(again), cx)
        });
        cx.run_until_parked();
        assert_eq!(editor_text(window, cx).as_deref(), Some(DRAFT));
    }
}
