//! The right pane: the continuous multi-file diff for the current
//! selection — every changed file in one scroll, with the file tree as its
//! map and navigation, not a gate.

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    div, prelude::*, px, AnyElement, Bounds, Context, Div, Entity, Focusable, FontWeight,
    MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, ScrollStrategy, UniformListScrollHandle,
    Window,
};
use jiji_core::snapshot::{ChangeDiff, GraphNode, NodeKind, RegionChoice};

mod loading;

use super::{ShownDiff, WorkbenchView};
use crate::app::{DiffKey, DiffLayout, DiffRead, UiIntent};
use crate::diff::model::{LineTotals, Prepared, HEADER_H};
use crate::diff::view::{DiffEvent, DiffTarget, ResolveOffer};
use crate::logic::conflicts::{can_take_side, merge_tool_label};
use crate::logic::graph::node_row_height;
use crate::logic::inspect::{find_node, range_compare_from, resolve_compare_from, CompareMode};
use crate::logic::merge::{drawn_first_parent, is_clean_merge, parent_name};
use crate::logic::text::short_id;
use crate::logic::tree::{active_row_key, visible_tree_rows, TreeRow};
use crate::theme::{theme, Theme, RADIUS_S, TEXT_M, TEXT_S, TEXT_XS};
use crate::ui::splitter::{moved, splitter, Narrower, Narrowest, Wider, Widest, STEP};
use crate::ui::vertical_only;
use crate::ui::{
    all_clear, bounds_probe, btn, empty_state, h_flex, icon, icon_btn, keyboard_on, lead_bar, ring,
    scrollbar, segmented, tooltip, tree_line, v_flex, IconName, InputEvent, NodeExt as _, Segment,
    Tabbable as _, TextInput,
};

pub(super) const TREE_MIN: f32 = 160.;
pub(super) const TREE_MAX: f32 = 400.;
const TREE_INITIAL: f32 = 220.;
pub(super) const TREE_ROW_H: f32 = 25.;
pub(super) const TREE_PADDING: f32 = 4.;
const TREE_MIN_H: f32 = HEADER_H + TREE_PADDING * 2. + TREE_ROW_H * 3.;

/// The tree button and the jump menu describe the actual layout, while
/// the preference survives a narrow window or a single-file change.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum FileTree {
    Below,
    Beside,
    Hidden,
    Unavailable(&'static str),
}

impl FileTree {
    pub(super) fn visible(self) -> bool {
        matches!(self, Self::Below | Self::Beside)
    }

    fn orientation(self) -> gpui::Orientation {
        if self == Self::Below {
            gpui::Orientation::Horizontal
        } else {
            gpui::Orientation::Vertical
        }
    }
}

gpui::actions!(
    file_tree,
    [
        TreeDown,
        TreeUp,
        TreeHome,
        TreeEnd,
        TreeLeft,
        TreeRight,
        TreeActivate
    ]
);

pub fn bind_keys(cx: &mut gpui::App) {
    let tree = Some("FileTree");
    cx.bind_keys([
        gpui::KeyBinding::new("down", TreeDown, tree),
        gpui::KeyBinding::new("up", TreeUp, tree),
        gpui::KeyBinding::new("home", TreeHome, tree),
        gpui::KeyBinding::new("end", TreeEnd, tree),
        gpui::KeyBinding::new("left", TreeLeft, tree),
        gpui::KeyBinding::new("right", TreeRight, tree),
        gpui::KeyBinding::new("enter", TreeActivate, tree),
        gpui::KeyBinding::new("space", TreeActivate, tree),
    ]);
}

#[derive(Clone, Copy)]
pub(super) enum TreeKey {
    Down,
    Up,
    Home,
    End,
    Left,
    Right,
    Activate,
}

struct TreeViewport {
    rows: Arc<Vec<TreeRow>>,
    // Only folds need a map from visible positions to the source rows.
    visible: Option<Vec<usize>>,
    active: String,
    width: f32,
}

impl TreeViewport {
    fn count(&self) -> usize {
        self.visible.as_ref().map_or(self.rows.len(), Vec::len)
    }

    fn index(&self, position: usize) -> usize {
        self.visible
            .as_ref()
            .map_or(position, |indices| indices[position])
    }
}

/// A press can become a drag instead of a selection. Until release the
/// continuation must stay separate from the visible comparison.
struct Press {
    key: DiffKey,
    preview: DiffRead,
    loading: loading::Loading,
}

pub(super) struct DiffState {
    /// The comparison the selection asks for.
    want: Option<DiffKey>,
    /// What the surface holds.
    pub(super) loaded: Option<(DiffKey, Arc<ChangeDiff>)>,
    pub(super) error: Option<String>,
    /// The fetch outlasted the slow timer.
    slow: bool,
    /// A completed read may reach the window first, or its waiting task.
    /// Only the first delivery of the current generation can install it.
    pending: Option<crate::app::PendingDiff>,
    seq: u64,
    press: Option<Press>,
    loading: loading::Loading,
    travel: Option<(std::time::Instant, String, bool)>,
    pub(super) layout: DiffLayout,
    pub(super) ignore_whitespace: bool,
    pub(super) tree_on: bool,
    /// An explicit request for just the files while the graph is hidden.
    pub(super) tree_only: bool,
    tree_beside: bool,
    pub(super) tree_width: f32,
    tree_height: Option<f32>,
    tree_resizing: Option<FileTree>,
    tree_viewport: f32,
    pub(super) tree_rows: Arc<Vec<TreeRow>>,
    pub(super) tree_collapsed: HashSet<String>,
    pub(super) tree_scroll: UniformListScrollHandle,
    pub(super) tree_focus: gpui::FocusHandle,
    pub(super) tree_divider: gpui::FocusHandle,
    /// The row keyboard travel is on (a directory's or a file's path).
    pub(super) tree_cursor: Option<String>,
    /// The row last brought into view for the file being read.
    tree_revealed: Option<String>,
    pub(super) active_file: usize,
    pub(super) totals: LineTotals,
    find_open: bool,
    find_input: Entity<TextInput>,
    resolve_error: Option<String>,
    open_conflict: Option<(String, String)>,
    open_file: Option<(String, String)>,
    /// The selection a change-pinned comparison was picked for.
    pub(super) pinned_to: Option<String>,
    bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl DiffState {
    pub(super) fn new(
        layout: DiffLayout,
        find_input: Entity<TextInput>,
        tree_focus: gpui::FocusHandle,
        tree_divider: gpui::FocusHandle,
        store: &crate::store::Store,
    ) -> Self {
        Self {
            tree_focus,
            tree_divider,
            tree_cursor: None,
            tree_revealed: None,
            want: None,
            loaded: None,
            error: None,
            slow: false,
            pending: None,
            seq: 0,
            press: None,
            loading: loading::Loading::default(),
            travel: None,
            ignore_whitespace: false,
            layout,
            tree_on: store.pref("diff.tree").unwrap_or(true),
            tree_only: false,
            tree_beside: store.flag("pane.files_beside"),
            tree_width: store
                .pref::<f32>("pane.filetree")
                .filter(|width| (TREE_MIN..=TREE_MAX).contains(width))
                .unwrap_or(TREE_INITIAL),
            tree_height: store
                .pref::<f32>("pane.files_height")
                .filter(|h| *h >= TREE_MIN_H),
            tree_resizing: None,
            tree_viewport: 0.,
            tree_rows: Arc::default(),
            tree_collapsed: HashSet::new(),
            tree_scroll: UniformListScrollHandle::new(),
            active_file: 0,
            totals: LineTotals::default(),
            find_open: false,
            find_input,
            resolve_error: None,
            open_conflict: None,
            open_file: None,
            pinned_to: None,
            bounds: Rc::default(),
        }
    }

    pub(super) fn navigating(&mut self, id: &str, now: std::time::Instant) {
        let rapid = self
            .travel
            .as_ref()
            .is_some_and(|(last, _, _)| now.duration_since(*last) < Duration::from_millis(75));
        self.travel = Some((now, id.to_owned(), rapid));
    }

    fn rapid(&self, cx: &gpui::App) -> bool {
        self.travel.as_ref().is_some_and(|(last, id, rapid)| {
            *rapid
                && Some(id) == self.want.as_ref().map(|k| &k.id)
                && cx
                    .background_executor()
                    .now()
                    .saturating_duration_since(*last)
                    < Duration::from_millis(75)
        })
    }

    pub(super) fn refreshing(&self, old: &DiffKey) -> bool {
        self.want
            .as_ref()
            .is_some_and(|key| key.same_comparison(old))
    }

    pub(super) fn review_reader(&self) -> Option<(DiffKey, Arc<dyn jiji_core::reader::Reader>)> {
        // A rewrite can remove the last path. Keep the review accessible
        // for notes and decisions that lost their anchors.
        let (key, _) = self.loaded.as_ref()?;
        if !self.fresh() || !key.editable() {
            return None;
        }
        Some((key.clone(), self.loading.reader()?))
    }

    pub(super) fn expanded_file(&self) -> Option<usize> {
        self.loading.expanded()
    }

    pub(super) fn totals_status(&self) -> Option<&'static str> {
        if self.loading.pairing() {
            Some("Matching…")
        } else if !self.totals.complete || self.current().is_some_and(|d| d.truncated) {
            Some(if self.loading.pending() {
                "Counting…"
            } else {
                "Partial"
            })
        } else {
            None
        }
    }

    fn side_limit(&self, width: f32) -> f32 {
        let code = if self.layout == DiffLayout::Split {
            800.
        } else {
            520.
        };
        (width - code - 1.).min(TREE_MAX)
    }

    fn fits_beside(&self, width: f32) -> bool {
        self.side_limit(width) >= TREE_INITIAL
    }

    fn placement(&self, width: f32, files: usize, covered: bool, collapsed: bool) -> FileTree {
        if covered {
            FileTree::Unavailable("Return to the diff to see the file tree")
        } else if files < 2 {
            FileTree::Unavailable("The file tree appears for changes with multiple files")
        } else if collapsed {
            if !self.fits_beside(width) {
                FileTree::Unavailable("Show the graph to see files below it")
            } else if self.tree_only {
                FileTree::Beside
            } else {
                FileTree::Hidden
            }
        } else if !self.tree_on {
            FileTree::Hidden
        } else if self.tree_beside && self.fits_beside(width) {
            FileTree::Beside
        } else {
            FileTree::Below
        }
    }

    /// The loaded diff when it is the one the selection asks for.
    pub(super) fn current(&self) -> Option<&Arc<ChangeDiff>> {
        match (&self.loaded, &self.want) {
            (Some((loaded, diff)), Some(want)) if loaded.same_comparison(want) => Some(diff),
            _ => None,
        }
    }

    /// Current, and read at the operation and repo on screen: only then
    /// may it supply file mutations.
    pub(super) fn fresh(&self) -> bool {
        !self.loading.pairing()
            && matches!((&self.loaded, &self.want), (Some((loaded, _)), Some(want)) if loaded == want)
    }
}

impl WorkbenchView {
    pub(super) fn on_diff_event(
        &mut self,
        event: &DiffEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            DiffEvent::Pick(file, part) => self.pick_part(*file, *part, cx),
            DiffEvent::ConfirmSplit => {
                if self.split_picks().is_some() {
                    self.submit_split(window, cx);
                }
            }
            DiffEvent::FindProgress => cx.notify(),
            DiffEvent::OpenNote(id) => self.show_note(*id, cx),
            DiffEvent::Review { file, hunk, note } => {
                self.review_part(*file, *hunk, *note, window, cx)
            }
            DiffEvent::ActiveFile(file) => {
                self.diff.active_file = *file;
                self.ensure_file(*file, cx);
                cx.notify();
            }
            DiffEvent::Resolve(file, choices) => {
                if let Some(file) = self.surface.read(cx).files().get(*file) {
                    let path = file.path.to_string();
                    let revision = file.revision.as_ref().map(ToString::to_string);
                    self.resolve_file(path, revision, choices.clone(), cx);
                }
            }
            DiffEvent::Context { position, target } => {
                self.open_diff_menu(*position, target.clone(), window, cx);
            }
        }
    }

    pub(super) fn on_find_input(
        &mut self,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Change => {
                let query = self.diff.find_input.read(cx).text().to_owned();
                self.surface.update(cx, |surface, cx| {
                    if surface.set_find(&query, cx) > 0 {
                        surface.reveal_match(cx);
                    }
                });
            }
            InputEvent::Submit => self
                .surface
                .update(cx, |surface, cx| surface.find_step(1, cx)),
            InputEvent::SubmitBack => self
                .surface
                .update(cx, |surface, cx| surface.find_step(-1, cx)),
            InputEvent::Cancel => self.close_find(window, cx),
            InputEvent::Blur => {}
        }
        cx.notify();
    }

    // ── What to show ──

    /// What the diff is measured from for the current subject: an active
    /// range owns the comparison (root parent → head, always), else the
    /// compare mode resolves against the selection.
    pub(super) fn compare_from(&self, range: Option<&[String]>, node: &str) -> Option<String> {
        match range {
            Some(range) => range_compare_from(&self.snapshot, range),
            None => resolve_compare_from(&self.snapshot, node, &self.compare),
        }
    }

    pub(super) fn op_id(&self) -> String {
        let ops = &self.snapshot.operations;
        ops.iter()
            .find(|op| op.is_current)
            .or(ops.first())
            .map(|op| op.id.clone())
            .unwrap_or_default()
    }

    /// Split and conflict resolution both act on the exact parent diff.
    pub(super) fn show_editable_diff(&mut self, cx: &mut Context<Self>) {
        self.app.update(cx, |model, cx| {
            let ui = &mut model.tab_mut().ui;
            ui.annotate = None;
            ui.evolution = None;
            cx.notify();
        });
        self.diff.ignore_whitespace = false;
        self.set_compare(CompareMode::Parent, cx);
    }

    pub(super) fn set_compare(&mut self, mode: CompareMode, cx: &mut Context<Self>) {
        let (_, node) = self.subject(cx);
        self.diff.pinned_to = match &mode {
            CompareMode::Change(_) => node,
            _ => None,
        };
        self.compare = mode;
        self.sync_diff(cx);
        cx.notify();
    }

    /// Point the surface at the selection: fetch when the comparison (or
    /// the operation it was read at) changed, keep the previous diff on
    /// screen meanwhile.
    pub(super) fn sync_diff(&mut self, cx: &mut Context<Self>) {
        let (range, node) = self.subject(cx);
        let Some(node) = node else {
            self.diff.want = None;
            self.diff.pending = None;
            self.diff.seq += 1;
            self.diff.loading = loading::Loading::default();
            self.diff.error = None;
            self.diff.resolve_error = None;
            self.shown = None;
            return;
        };
        // A pinned change comparison belongs to the pair it was picked
        // for; moving the selection anywhere else drops back to the
        // parent diff — otherwise every later selection keeps comparing
        // against a change that stopped mattering.
        if matches!(self.compare, CompareMode::Change(_))
            && self.diff.pinned_to.as_deref() != Some(node.as_str())
        {
            self.compare = CompareMode::Parent;
            self.diff.pinned_to = None;
        }
        let from = self.compare_from(range.as_deref(), &node);
        let key = DiffKey {
            ignore_whitespace: self.diff.ignore_whitespace,
            repo: self.snapshot.repo_path.clone(),
            op: self.op_id(),
            from,
            id: node,
        };
        if self.diff.want.as_ref() != Some(&key) {
            if self.diff.want.as_ref().is_none_or(|want| want.id != key.id) {
                self.diff.resolve_error = None;
            }
            self.request_diff(key, cx);
        }
        self.sync_resolve_offer(cx);
    }

    fn request_diff(&mut self, key: DiffKey, cx: &mut Context<Self>) {
        crate::headless::timing("request", &key.id, self.diff.seq as usize + 1);
        self.diff.want = Some(key.clone());
        self.diff.pending = None;
        self.diff.seq += 1;
        let seq = self.diff.seq;
        self.diff.error = None;
        self.diff.slow = false;
        let read = self
            .app
            .update(cx, |model, cx| model.fetch_diff(key.clone(), cx));
        let press = self
            .diff
            .press
            .take()
            .filter(|press| press.key == key && press.preview.same_read(&read));
        let started = press.is_some();
        self.diff.loading = press.map(|p| p.loading).unwrap_or_default();
        let pending = match read {
            // Read and laid out before: on screen in this same frame.
            DiffRead::Ready(prepared) => {
                crate::headless::timing("cached", &key.id, prepared.doc().lines.len());
                self.show_diff(key, prepared, cx);
                return;
            }
            DiffRead::Pending(pending) => pending,
        };
        if !started && !self.diff.rapid(cx) {
            self.diff
                .loading
                .begin_pairing(DiffRead::Pending(pending.clone()), cx);
        }
        let stale = self
            .diff
            .loaded
            .as_ref()
            .is_some_and(|(loaded, _)| *loaded != key);
        self.surface
            .update(cx, |surface, cx| surface.set_stale(stale, cx));
        // The skeleton appears only when the fetch outlasts this beat, so
        // it never flashes on a fast switch.
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.diff.seq == seq && !this.diff.fresh() {
                    this.diff.slow = true;
                    cx.notify();
                }
            });
        })
        .detach();
        self.diff.pending = Some(pending.clone());
        cx.spawn(async move |this, cx| {
            let result = pending.await;
            let _ = this.update(cx, |this, cx| this.deliver_diff(seq, result, cx));
        })
        .detach();
        cx.notify();
    }

    /// An ordinary render can run before a worker's wakeup reaches
    /// the main queue. Poll only when already drawing. An empty
    /// poll schedules no frame and holds no reference to the view.
    pub(super) fn use_ready_diff(&mut self, cx: &mut Context<Self>) {
        use futures::FutureExt as _;
        if let Some(pending) = &self.diff.pending {
            if let Some(result) = pending.clone().now_or_never() {
                self.deliver_diff(self.diff.seq, result, cx);
            }
        }
    }

    fn deliver_diff(
        &mut self,
        seq: u64,
        result: crate::host::HostResult<Prepared>,
        cx: &mut Context<Self>,
    ) {
        if self.diff.seq != seq || self.diff.pending.take().is_none() {
            return;
        }
        self.diff.slow = false;
        match result {
            Ok(prepared) => {
                if let Some(key) = self.diff.want.clone() {
                    self.show_diff(key, prepared, cx);
                }
            }
            Err(error) => self.diff.error = Some(error.message),
        }
        cx.notify();
    }

    /// Put a diff the selection asked for on the surface.
    fn show_diff(&mut self, key: DiffKey, prepared: Prepared, cx: &mut Context<Self>) {
        // A refetch of the same comparison (a new operation landed) keeps
        // the reader's place.
        let keep = self
            .diff
            .loaded
            .as_ref()
            .is_some_and(|(loaded, _)| loaded.same_comparison(&key));
        let prepared = if !keep && prepared.page().is_some_and(|p| p.reader.renames_pending()) {
            if let Some(paired) = self.diff.loading.take_paired() {
                self.app
                    .update(cx, |m, _| m.diffs.insert(key.clone(), paired.clone()));
                paired
            } else {
                prepared
            }
        } else {
            prepared
        };
        crate::headless::timing("show", &key.id, prepared.doc().lines.len());
        self.surface.update(cx, |surface, cx| {
            surface.set_doc(&prepared, keep, cx);
            surface.set_stale(false, cx);
        });
        if !keep {
            // Another comparison is another tree: folds and place start
            // over.
            self.diff.tree_collapsed.clear();
            self.diff.tree_scroll = UniformListScrollHandle::new();
            self.diff.tree_cursor = None;
            self.diff.tree_revealed = None;
            self.diff.active_file = 0;
        }
        let diff = prepared.diff().clone();
        self.shown = Some(ShownDiff {
            id: diff.id.clone(),
            from: diff.from.clone(),
        });
        self.diff.loaded = Some((key, diff));
        self.diff.loading.install(prepared.page().cloned());
        self.sync_review(cx);
        self.select_dropped_files();
        self.rebuild_tree(cx);
        self.refind(cx);
        self.reveal_file(cx);
        self.reveal_conflict(cx);
        self.sync_resolve_offer(cx);
        // Keep cache hits and the first hunk immediate. During a held
        // arrow key, coalesce the remaining page, stats and neighbor reads.
        if self.diff.rapid(cx) {
            let seq = self.diff.seq;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(36))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.diff.seq == seq {
                        this.start_loading(cx);
                        this.prefetch_neighbors(cx);
                    }
                });
            })
            .detach();
        } else {
            self.start_loading(cx);
            self.prefetch_neighbors(cx);
        }
        cx.notify();
        crate::headless::timing("shown", &prepared.diff().id, prepared.doc().lines.len());
    }

    /// The error band's Retry: read the comparison the selection asks for
    /// again.
    pub(super) fn retry_diff(&mut self, cx: &mut Context<Self>) {
        if let Some(key) = self.diff.want.clone() {
            self.request_diff(key, cx);
        }
    }

    /// Plain clicks and one-step keyboard moves leave a pinned pair.
    fn next_diff(&self, id: &str) -> DiffKey {
        let mode = match &self.compare {
            CompareMode::Change(_) => &CompareMode::Parent,
            mode => mode,
        };
        DiffKey {
            ignore_whitespace: self.diff.ignore_whitespace,
            repo: self.snapshot.repo_path.clone(),
            op: self.op_id(),
            from: resolve_compare_from(&self.snapshot, id, mode),
            id: id.to_owned(),
        }
    }

    /// A click starts with a press but commits on release. Use that time
    /// for a read-only preview on local repositories. A drag, a cancelled
    /// click or a new operation can leave only a keyed entry in the LRU.
    pub(super) fn prepare_click(&mut self, id: &str, cx: &mut Context<Self>) {
        self.diff.press = None;
        let app = self.app.read(cx);
        if app.on_remote()
            || app.ui().selected_node.as_deref() == Some(id)
            || self.drag.active
            || self.header.acting
        {
            return;
        }
        let key = self.next_diff(id);
        let preview = self
            .app
            .update(cx, |model, cx| model.fetch_diff(key.clone(), cx));
        if let DiffRead::Ready(prepared) = &preview {
            prepared.highlighting(cx.background_executor());
            if !prepared
                .page()
                .is_some_and(|page| page.reader.renames_pending())
            {
                return;
            }
        }
        let mut loading = loading::Loading::default();
        loading.begin_pairing(preview.clone(), cx);
        self.diff.press = Some(Press {
            key,
            preview,
            loading,
        });
    }

    pub(super) fn cancel_click(&mut self) {
        self.diff.press = None;
    }

    /// GPUI delivers mouse up and click in the same dispatch. Leave the
    /// continuation available for that click, then retire a missed drop.
    pub(super) fn finish_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.diff.press.is_some() {
            cx.defer_in(window, |this, _, _| this.cancel_click());
        }
    }

    /// Warm the cache for the selections one arrow-key step away, so
    /// walking the graph swaps diffs without a fetch wait. Neighbors of a
    /// pinned comparison get their parent diff — moving the selection
    /// exits the pinned pair.
    fn prefetch_neighbors(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.app.read(cx).ui().selected_node.clone() else {
            return;
        };
        let order = self.walkable();
        let Some(at) = order
            .iter()
            .position(|&i| self.snapshot.nodes[i].id == selected)
        else {
            return;
        };
        let neighbors: Vec<DiffKey> = [at.checked_sub(1), Some(at + 1)]
            .into_iter()
            .flatten()
            .filter_map(|ix| order.get(ix))
            .map(|&i| self.next_diff(&self.snapshot.nodes[i].id))
            .collect();
        self.app.update(cx, |model, cx| {
            for key in neighbors {
                model.prefetch_diff(key, cx);
            }
        });
    }

    pub(super) fn reveal_pending_tree(&mut self, cx: &mut Context<Self>) {
        if self.app.read(cx).graph_collapsed {
            self.diff.tree_only = true;
        } else {
            self.diff.tree_on = true;
        }
        self.diff.tree_collapsed.clear();
        self.diff.tree_cursor = None;
        self.diff.tree_revealed = None;
        self.next_pending(cx);
    }

    pub(super) fn rebuild_tree(&mut self, cx: &mut Context<Self>) {
        let surface = self.surface.read(cx);
        let tree = if let Some(status) = self.review_status().filter(|_| self.review.only_pending) {
            let filtered = surface.tree_index(Some(&|i| {
                status
                    .files
                    .get(i)
                    .is_some_and(|f| !f.reviewed_by(jiji_core::review::HUMAN))
            }));
            self.diff.tree_revealed = None;
            self.diff.tree_cursor = None;
            filtered
        } else {
            surface.tree_index(None)
        };
        self.diff.tree_rows = tree.rows;
        self.diff.totals = tree.totals;
    }

    /// Resolve on conflicted file headers: only on the change's own diff —
    /// a comparison span can mark files conflicted at its endpoints, but
    /// the action rewrites the selection.
    fn sync_resolve_offer(&mut self, cx: &mut Context<Self>) {
        let offer = self.diff.want.as_ref().and_then(|want| {
            if !want.editable()
                || !self.diff.fresh()
                || !self
                    .diff
                    .loaded
                    .as_ref()?
                    .1
                    .files
                    .iter()
                    .any(|file| file.has_conflict)
                || !can_take_side(&self.snapshot, Some(&want.id))
            {
                return None;
            }
            let resolving = self.app.read(cx).ui().resolving_conflict.clone();
            Some(ResolveOffer {
                external: false,
                tool: self
                    .snapshot
                    .resolve_tool
                    .as_deref()
                    .map(|t| merge_tool_label(t).to_owned().into()),
                waiting: resolving
                    .as_ref()
                    .filter(|(change, _)| *change == want.id)
                    .map(|(_, path)| path.clone()),
                disabled: resolving.is_some(),
            })
        });
        self.surface
            .update(cx, |surface, cx| surface.set_resolve(offer, cx));
    }

    fn resolve_file(
        &mut self,
        path: String,
        revision: Option<String>,
        choices: Vec<Option<RegionChoice>>,
        cx: &mut Context<Self>,
    ) {
        let Some(want) = self
            .diff
            .want
            .as_ref()
            .filter(|w| w.editable() && self.diff.fresh())
        else {
            return;
        };
        let change = want.id.clone();
        self.diff.resolve_error = None;
        let task = self.app.update(cx, |model, cx| {
            if choices.is_empty() {
                model.resolve_conflict(change, path, cx)
            } else {
                model.mutate(cx, move |backend, repo| {
                    backend.resolve_regions(
                        repo,
                        &change,
                        &path,
                        revision.as_deref().unwrap_or_default(),
                        &choices,
                    )
                })
            }
        });
        cx.spawn(async move |this, cx| {
            if let Err(error) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.diff.resolve_error = Some(error.message);
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    // ── Layout, tree, find ──

    pub(super) fn set_layout(&mut self, layout: DiffLayout, cx: &mut Context<Self>) {
        self.diff.layout = layout;
        let name = match layout {
            DiffLayout::Unified => "unified",
            DiffLayout::Split => "split",
        };
        self.app
            .update(cx, |model, _| model.store.set_pref("diff.layout", &name));
        self.surface.update(cx, |surface, cx| {
            surface.set_split(layout == DiffLayout::Split, cx)
        });
        self.set_evolution_layout(layout, cx);
        self.file_layout(layout, cx);
        cx.notify();
    }

    fn toggle_tree(&mut self, cx: &mut Context<Self>) {
        if self.app.read(cx).graph_collapsed {
            self.diff.tree_only = !self.diff.tree_only;
        } else {
            self.diff.tree_on = !self.diff.tree_on;
            self.app.update(cx, |model, _| {
                model.store.set_pref("diff.tree", &self.diff.tree_on)
            });
        }
        cx.notify();
    }

    pub(super) fn dock_tree(&mut self, beside: bool, cx: &mut Context<Self>) {
        self.diff.tree_beside = beside;
        self.app.update(cx, |model, _| {
            model.store.set_pref("pane.files_beside", &beside)
        });
        cx.notify();
    }

    pub(super) fn jump_to_file(&mut self, index: usize, cx: &mut Context<Self>) {
        self.ensure_file(index, cx);
        self.surface
            .update(cx, |surface, cx| surface.scroll_to_file(index, cx));
    }

    pub(crate) fn visible_path(&self, repo: &str, id: &str, cx: &gpui::App) -> Option<String> {
        if self.snapshot.repo_path != repo
            || self.diff.want.as_ref()?.id != id
            || !self.diff.fresh()
        {
            return None;
        }
        self.surface
            .read(cx)
            .files()
            .get(self.diff.active_file)
            .map(|f| f.path.to_string())
    }

    fn reveal_file(&mut self, cx: &mut Context<Self>) {
        let Some((id, path)) = self.diff.open_file.take() else {
            return;
        };
        if self.diff.want.as_ref().is_some_and(|k| k.id == id) {
            let index = self
                .surface
                .read(cx)
                .files()
                .iter()
                .position(|f| f.path == path);
            if let Some(index) = index {
                self.jump_to_file(index, cx);
            } else {
                self.diff.resolve_error = Some(format!("{path} is no longer in this change."));
            }
        }
    }

    fn reveal_conflict(&mut self, cx: &mut Context<Self>) {
        let Some((id, path)) = self.diff.open_conflict.take() else {
            return;
        };
        if self
            .diff
            .want
            .as_ref()
            .is_some_and(|key| key.id == id && key.editable())
            && !self
                .surface
                .update(cx, |s, cx| s.reveal_conflict(&path, cx))
        {
            self.diff.resolve_error = Some(format!("No conflict for {path} in this diff."));
        }
    }

    fn refind(&mut self, cx: &mut Context<Self>) {
        if !self.diff.find_open {
            return;
        }
        // Another diff on screen: matches carry over, the position resets.
        let query = self.diff.find_input.read(cx).text().to_owned();
        self.surface.update(cx, |surface, cx| {
            surface.set_find(&query, cx);
        });
    }

    /// ⌘F: the query persists while the bar is open, across selections —
    /// walking a stack with a term in hand is the point. A one-line text
    /// selection in hand becomes the query: the "find this" flow.
    pub(super) fn open_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(selection) = self.surface.read(cx).selection_on_one_line() {
            self.diff
                .find_input
                .update(cx, |input, cx| input.set_text(selection, cx));
        }
        self.diff.find_open = true;
        self.refind(cx);
        self.diff.find_input.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all_text(cx);
        });
        cx.notify();
    }

    fn close_find(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.diff.find_open {
            return;
        }
        self.diff.find_open = false;
        self.surface.update(cx, |surface, cx| {
            surface.clear_find(cx);
            window.focus(&surface.focus_handle(cx), cx);
        });
        cx.notify();
    }

    /// Esc with the find bar up closes it first.
    pub(super) fn dismiss_find(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let open = self.diff.find_open;
        if open {
            self.close_find(window, cx);
        }
        open
    }

    /// Intents the diff pane owns: layout, the file tree, find.
    pub(super) fn take_diff_intent(
        &mut self,
        intent: UiIntent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match intent {
            UiIntent::Layout(layout) => self.set_layout(layout, cx),
            UiIntent::FileTree => self.toggle_tree(cx),
            UiIntent::File(path) => {
                self.show_editable_diff(cx);
                if let Some(key) = &self.diff.want {
                    self.diff.open_file = Some((key.id.clone(), path));
                    if self.diff.fresh() {
                        self.reveal_file(cx);
                    }
                    cx.defer_in(window, |this, window, cx| {
                        window.focus(&this.surface.focus_handle(cx), cx)
                    });
                }
            }
            UiIntent::Conflict(path) => {
                self.show_editable_diff(cx);
                if let Some(key) = &self.diff.want {
                    self.diff.open_conflict = Some((key.id.clone(), path));
                    if self.diff.fresh() {
                        self.reveal_conflict(cx);
                    }
                    cx.defer_in(window, |this, window, cx| {
                        window.focus(&this.surface.focus_handle(cx), cx);
                    });
                }
            }
            UiIntent::Find if self.diff.want.is_some() => {
                self.open_find(window, cx);
            }
            _ => {}
        }
    }

    /// Keep the two lists together if the whole graph fits. Otherwise
    /// give the files only the space their rows need, up to two fifths
    /// of the pane. Folding folders never moves the divider.
    fn automatic_tree_height(&self, space: f32) -> f32 {
        let rows = &self.model.rows;
        if self.mode == super::WorkbenchMode::Graph
            && !self.snapshot.truncated
            && !self.snapshot.workstreams.is_empty()
            && rows.len() as f32 * super::ELISION_ROW_HEIGHT <= space
        {
            let graph =
                2. * super::GRAPH_PAD_Y + rows.iter().map(|row| self.row_height(row)).sum::<f32>();
            if space - graph >= space / 3. {
                return space - graph;
            }
        }
        let natural = HEADER_H + 2. * TREE_PADDING + self.diff.tree_rows.len() as f32 * TREE_ROW_H;
        natural.min((space * 0.40).round())
    }

    fn tree_size(&self, place: FileTree) -> (f32, f32, f32) {
        if place == FileTree::Below {
            let space = self.workbench_height - crate::theme::TOOLBAR_H - 1.;
            let max =
                (space - 2. * super::GRAPH_PAD_Y - 6. * node_row_height(self.density)).max(0.);
            let min = TREE_MIN_H.min(max);
            let height = self
                .diff
                .tree_height
                .unwrap_or_else(|| self.automatic_tree_height(space));
            (height.clamp(min, max), min, max)
        } else {
            let max = self.diff.side_limit(self.diff_width).max(TREE_MIN);
            (self.diff.tree_width.min(max), TREE_MIN, max)
        }
    }

    fn size_tree(&mut self, place: FileTree, size: f32) {
        let (_, min, max) = self.tree_size(place);
        let size = size.round().clamp(min, max);
        if place == FileTree::Below {
            self.diff.tree_height = Some(size);
        } else {
            self.diff.tree_width = size;
        }
    }

    pub(super) fn drag_tree_divider(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(place) = self.diff.tree_resizing else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_tree_resize(cx);
            return;
        }
        let size = if place == FileTree::Below {
            self.bounds.get().bottom() - event.position.y
        } else {
            event.position.x - self.diff.bounds.get().left()
        };
        self.size_tree(place, size.into());
        cx.notify();
    }

    pub(super) fn end_tree_resize(&mut self, cx: &mut Context<Self>) {
        if let Some(place) = self.diff.tree_resizing.take() {
            self.keep_tree_size(place, cx);
        }
    }

    fn nudge_tree(&mut self, place: FileTree, by: f32, cx: &mut Context<Self>) {
        let (size, min, max) = self.tree_size(place);
        self.size_tree(place, moved(size, min, max, by));
        self.keep_tree_size(place, cx);
    }

    fn keep_tree_size(&mut self, place: FileTree, cx: &mut Context<Self>) {
        self.app.update(cx, |model, _| {
            if place == FileTree::Below {
                if let Some(height) = self.diff.tree_height {
                    model.store.set_pref("pane.files_height", &height);
                } else {
                    model.store.clear_pref("pane.files_height");
                }
            } else {
                model.store.set_pref("pane.filetree", &self.diff.tree_width);
            }
        });
        cx.notify();
    }

    fn tree_divider(
        &self,
        place: FileTree,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (size, min, max) = self.tree_size(place);
        let press = cx.listener(move |this: &mut Self, _: &MouseDownEvent, _, cx| {
            this.diff.tree_resizing = Some(place);
            cx.notify();
        });
        let click = cx.listener(move |this: &mut Self, event: &gpui::ClickEvent, _, cx| {
            if event.click_count() == 2 {
                if place == FileTree::Below {
                    this.diff.tree_height = None;
                } else {
                    this.diff.tree_width = TREE_INITIAL;
                }
                this.keep_tree_size(place, cx);
            }
        });
        splitter(
            "tree-divider",
            "Resize file tree",
            &self.diff.tree_divider,
            place.orientation(),
            size,
            min,
            max,
            self.diff.tree_resizing == Some(place),
            window,
            cx,
            |grip| grip.on_mouse_down(MouseButton::Left, press).on_click(click),
        )
        .debug_selector(|| "tree-divider".into())
        .on_action(cx.listener(move |this, _: &Narrower, _, cx| this.nudge_tree(place, -STEP, cx)))
        .on_action(cx.listener(move |this, _: &Wider, _, cx| this.nudge_tree(place, STEP, cx)))
        .on_action(cx.listener(move |this, _: &Narrowest, _, cx| {
            this.nudge_tree(place, f32::NEG_INFINITY, cx)
        }))
        .on_action(
            cx.listener(move |this, _: &Widest, _, cx| this.nudge_tree(place, f32::INFINITY, cx)),
        )
    }

    // ── Rendering ──

    pub(super) fn diff_toggles(
        &mut self,
        tree: FileTree,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let ignore = self.diff.ignore_whitespace;
        let spaces = icon_btn("ignore-whitespace", IconName::Space)
            .size(24., 14.)
            .on(ignore)
            .pressed(ignore)
            .disabled(self.header.tray == super::header::Tray::Split)
            .tooltip(if self.header.tray == super::header::Tray::Split {
                "Splitting needs all whitespace changes visible"
            } else if ignore {
                "Show whitespace changes"
            } else {
                "Ignore whitespace changes (read only)"
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.diff.ignore_whitespace = !ignore;
                this.sync_diff(cx);
                cx.notify();
            }));
        let on = tree.visible();
        let tree = icon_btn("toggle-tree", IconName::ListTree)
            .size(24., 14.)
            .label("File tree")
            .on(on)
            .pressed(on)
            .disabled(matches!(tree, FileTree::Unavailable(_)))
            .tooltip(match tree {
                FileTree::Below | FileTree::Beside => "Hide the file tree",
                FileTree::Hidden => "Show the file tree",
                FileTree::Unavailable(reason) => reason,
            })
            .on_click(cx.listener(|this, _, _, cx| this.toggle_tree(cx)));
        let wrap = self.surface.read(cx).wrap;
        let wrapping = icon_btn("soft-wrap", IconName::Wrap)
            .size(24., 14.)
            .on(wrap)
            .pressed(wrap)
            .tooltip(if wrap {
                "Turn off soft wrap"
            } else {
                "Wrap long lines"
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                crate::headless::timing("wrap", "-", usize::from(!wrap));
                this.set_text_layout(!wrap, this.surface.read(cx).font_size, cx);
                this.app
                    .update(cx, |m, _| m.store.set_pref("diff.wrap", &!wrap));
            }));
        let panel = self.app.read(cx).ui().file_panel.is_some();
        let inspect = icon_btn("file-panel", IconName::FileText)
            .size(24., 15.)
            .on(panel)
            .pressed(panel)
            .tooltip(format!(
                "File history, preview and edit ({})",
                crate::shortcuts::display(cx, "⌘⇧I")
            ))
            .disabled(
                !panel
                    && (self.diff.current().is_none_or(|d| d.files.is_empty())
                        || self.app.read(cx).ui().selected_range.is_some()
                        || self.header.tray != super::header::Tray::None),
            )
            .on_click(cx.listener(|this, _, _, cx| this.toggle_file_panel(cx)));
        let active = self.review.open;
        let review = icon_btn("review-open", IconName::BadgeCheck)
            .label("Local review")
            .size(24., 15.)
            .on(active)
            .pressed(active)
            .disabled(
                panel
                    || self.diff.review_reader().is_none()
                    || self.header.tray != super::header::Tray::None,
            )
            .tooltip(format!(
                "Local review · Mark hunks and leave notes ({})",
                crate::shortcuts::display(cx, "⌘⇧R")
            ))
            .on_click(cx.listener(|this, _, _, cx| this.toggle_review(cx)));
        h_flex()
            .gap(px(2.))
            .child(inspect)
            .child(review)
            .child(spaces)
            .child(wrapping)
            .child(tree)
    }

    pub(super) fn zoom(&self, step: i8, cx: &mut Context<Self>) {
        let text = self.surface.read(cx);
        let size = if step == 0 {
            super::CODE_SIZE
        } else {
            text.font_size.saturating_add_signed(step).clamp(10, 24)
        };
        if text.font_size != size {
            self.set_text_layout(text.wrap, size, cx);
            self.app
                .update(cx, |m, _| m.store.set_pref("diff.font_size", &size));
        }
    }

    pub(super) fn set_text_layout(&self, wrap: bool, size: u8, cx: &mut Context<Self>) {
        for surface in [
            &self.surface,
            &self.evolution.surface,
            &self.file_panel.comparison_view,
        ] {
            surface.update(cx, |s, cx| s.set_text_layout(wrap, size, cx));
        }
        cx.notify();
    }

    pub(super) fn layout_toggle(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        segmented(
            "diff-layout",
            "Diff layout",
            vec![
                Segment::icon(DiffLayout::Unified, IconName::DiffUnified, "Unified diff"),
                Segment::icon(DiffLayout::Split, IconName::DiffSplit, "Side-by-side diff"),
            ],
            &self.diff.layout,
            cx,
            move |layout, _, cx| {
                let layout = *layout;
                let _ = this.update(cx, |this, cx| this.set_layout(layout, cx));
            },
        )
    }

    /// The diff's map, docked on the left: rows mirror the scroller — the
    /// file under the reading line carries the accent — and directories
    /// fold their subtree into an aggregate.
    /// Keyboard travel in the file tree — the WAI-ARIA tree contract,
    /// minus type-ahead: ↑/↓ and Home/End move, ← collapses a directory or
    /// climbs to the parent, → expands or steps in, Enter activates.
    pub(super) fn tree_key(&mut self, key: TreeKey, cx: &mut Context<Self>) {
        let rows = self.diff.tree_rows.clone();
        let visible = visible_tree_rows(&rows, &self.diff.tree_collapsed);
        if visible.is_empty() {
            return;
        }
        // Travel starts from the cursor, else from the file being read.
        let start = self.diff.tree_cursor.clone().unwrap_or_else(|| {
            let active = self
                .surface
                .read(cx)
                .files()
                .get(self.diff.active_file)
                .map(|file| file.path.to_string())
                .unwrap_or_default();
            active_row_key(&rows, &self.diff.tree_collapsed, &active).to_owned()
        });
        let index = visible
            .iter()
            .position(|row| row.path() == start)
            .unwrap_or(0);
        let last = visible.len() - 1;
        let row = visible[index];
        let target = match key {
            TreeKey::Down => (index + 1).min(last),
            TreeKey::Up => index.saturating_sub(1),
            TreeKey::Home => 0,
            TreeKey::End => last,
            TreeKey::Left => match row {
                TreeRow::Dir(dir) if !self.diff.tree_collapsed.contains(&dir.path) => {
                    self.diff.tree_collapsed.insert(dir.path.clone());
                    index
                }
                // The nearest row above that is one level out.
                _ => {
                    let depth = row.depth();
                    (0..index)
                        .rev()
                        .find(|&above| visible[above].depth() < depth)
                        .unwrap_or(index)
                }
            },
            TreeKey::Right => match row {
                TreeRow::Dir(dir) if self.diff.tree_collapsed.contains(&dir.path) => {
                    self.diff.tree_collapsed.remove(&dir.path);
                    index
                }
                TreeRow::Dir(_) => (index + 1).min(last),
                TreeRow::File(_) => index,
            },
            TreeKey::Activate => match row {
                TreeRow::Dir(dir) => {
                    if !self.diff.tree_collapsed.remove(&dir.path) {
                        self.diff.tree_collapsed.insert(dir.path.clone());
                    }
                    index
                }
                TreeRow::File(file) => {
                    let file_index = file.index;
                    self.diff.tree_cursor = Some(file.path.clone());
                    self.jump_to_file(file_index, cx);
                    return;
                }
            },
        };
        self.diff.tree_cursor = Some(visible[target].path().to_owned());
        self.diff
            .tree_scroll
            .scroll_to_item(target, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// A file row's right-click: the menu its diff header offers, through
    /// the same door — so its actions, what they act on and whether they
    /// are on offer while another diff loads are the header's.
    pub(super) fn open_tree_menu(
        &mut self,
        index: usize,
        position: gpui::Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self
            .surface
            .read(cx)
            .files()
            .get(index)
            .map(|file| file.path.to_string());
        let target = DiffTarget {
            file: Some(index),
            path,
            on_header: true,
            ..DiffTarget::default()
        };
        self.open_diff_menu(position, target, window, cx);
    }

    /// Fold only the outer folders. Opening one again reveals its files.
    fn fold_tree(&mut self, fold: bool, cx: &mut Context<Self>) {
        self.diff.tree_collapsed.clear();
        if fold {
            for row in self.diff.tree_rows.iter() {
                if let TreeRow::Dir(dir) = row {
                    if dir.depth == 0 {
                        self.diff.tree_collapsed.insert(dir.path.clone());
                    }
                }
            }
        }
        self.diff.tree_cursor = None;
        self.diff.tree_revealed = None;
        cx.notify();
    }

    fn render_tree(
        &mut self,
        place: FileTree,
        width: f32,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let rows = self.diff.tree_rows.clone();
        let can_dock = !self.app.read(cx).graph_collapsed && self.diff.fits_beside(self.diff_width);
        let folders = rows.iter().any(|row| matches!(row, TreeRow::Dir(_)));
        let room = width - 12. - (can_dock as u8 + folders as u8) as f32 * 24.;
        let mut head = h_flex()
            .h(px(HEADER_H))
            .flex_shrink_0()
            .px(px(6.))
            .bg(t.file_head)
            .border_b_1()
            .border_color(t.border2)
            .text_size(px(TEXT_S))
            .children(self.render_files_menu(Some(room), window, cx))
            .child(div().flex_1());
        if folders {
            let fold = self.diff.tree_collapsed.is_empty();
            let (glyph, tip) = if fold {
                (IconName::CollapseFolders, "Collapse all folders")
            } else {
                (IconName::ExpandFolders, "Expand all folders")
            };
            head = head.child(
                div().debug_selector(|| "fold-tree".into()).child(
                    icon_btn("fold-tree", glyph)
                        .size(24., 15.)
                        .tooltip(tip)
                        .on_click(cx.listener(move |this, _, _, cx| this.fold_tree(fold, cx))),
                ),
            );
        }
        if can_dock {
            let beside = place == FileTree::Below;
            let (glyph, tip) = if beside {
                (IconName::FilesBeside, "Move files next to the diff")
            } else {
                (IconName::FilesBelow, "Move files below the graph")
            };
            head = head.child(
                div().debug_selector(|| "dock-tree".into()).child(
                    icon_btn("dock-tree", glyph)
                        .size(24., 15.)
                        .tooltip(tip)
                        .on_click(cx.listener(move |this, _, _, cx| this.dock_tree(beside, cx))),
                ),
            );
        }
        let active_path = self
            .surface
            .read(cx)
            .files()
            .get(self.diff.active_file)
            .map(|file| file.path.to_string())
            .unwrap_or_default();
        let active = active_row_key(&rows, &self.diff.tree_collapsed, &active_path).to_owned();
        let visible = (!self.diff.tree_collapsed.is_empty()).then(|| {
            crate::logic::tree::visible_tree_indices(&rows, &self.diff.tree_collapsed).collect()
        });
        let viewport = TreeViewport {
            rows,
            visible,
            active,
            width,
        };
        let count = viewport.count();
        // The row standing for the file being read comes into view whenever
        // it changes: the diff scrolled on, or a fold made a directory
        // stand in for it. The scroller places it once this frame is laid
        // out.
        if self.diff.tree_revealed.as_deref() != Some(viewport.active.as_str()) {
            if let Some(ix) =
                (0..count).find(|&ix| viewport.rows[viewport.index(ix)].path() == viewport.active)
            {
                self.diff
                    .tree_scroll
                    .scroll_to_item(ix, ScrollStrategy::Nearest);
            }
            self.diff.tree_revealed = Some(viewport.active.clone());
        }
        let list = vertical_only(gpui::uniform_list(
            "file-tree-rows",
            count,
            cx.processor(move |this, range, window, cx| {
                this.tree_items(&viewport, range, window, cx)
            }),
        ))
        .size_full()
        .py(px(TREE_PADDING))
        .track_scroll(&self.diff.tree_scroll);
        let tree = div()
            .id("file-tree")
            .debug_selector(|| "file-tree".into())
            .role(gpui::Role::Tree)
            .aria_label("Changed files")
            .key_context("FileTree")
            .track_focus(&self.diff.tree_focus)
            .on_action(cx.listener(|this, _: &TreeDown, _, cx| this.tree_key(TreeKey::Down, cx)))
            .on_action(cx.listener(|this, _: &TreeUp, _, cx| this.tree_key(TreeKey::Up, cx)))
            .on_action(cx.listener(|this, _: &TreeHome, _, cx| this.tree_key(TreeKey::Home, cx)))
            .on_action(cx.listener(|this, _: &TreeEnd, _, cx| this.tree_key(TreeKey::End, cx)))
            .on_action(cx.listener(|this, _: &TreeLeft, _, cx| this.tree_key(TreeKey::Left, cx)))
            .on_action(cx.listener(|this, _: &TreeRight, _, cx| this.tree_key(TreeKey::Right, cx)))
            .on_action(
                cx.listener(|this, _: &TreeActivate, _, cx| this.tree_key(TreeKey::Activate, cx)),
            )
            .size_full()
            .child(list);
        v_flex().size_full().bg(t.gutter_surface).child(head).child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(tree)
                .child(scrollbar(
                    "file-tree-scrollbar",
                    &self.diff.tree_scroll.0.borrow().base_handle,
                )),
        )
    }

    fn tree_items(
        &self,
        viewport: &TreeViewport,
        range: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Vec<impl IntoElement> {
        let t = theme(cx);
        let width = viewport.width;
        let active = viewport.active.as_str();
        // The keyboard's place: where travel starts, the cursor or else the
        // file being read. It wears the ring while the keyboard drives the
        // tree, and is what assistive technology reads as focused.
        let focused = self.diff.tree_focus.is_focused(window);
        let cursor = self.diff.tree_cursor.as_deref().unwrap_or(active);
        let ringed = keyboard_on(&self.diff.tree_focus, window);
        range
            .map(|ix| {
                let row = &viewport.rows[viewport.index(ix)];
                // Rows run edge to edge, like the graph's: the one on screen
                // takes the selection fill and the leading bar.
                let here = cursor == row.path();
                let base = h_flex()
                    .id(("tree-row", ix))
                    .role(gpui::Role::TreeItem)
                    .aria_level(row.depth() + 1)
                    .when(ix + 1 == viewport.count(), |el| {
                        el.debug_selector(|| "tree-last".into())
                    })
                    .aria_selected(active == row.path())
                    .when(focused && here, |el| el.aria_active_descendant())
                    .when(ringed && here, |el| el.shadow(ring(t.accent)))
                    .relative()
                    .w_full()
                    .h(px(TREE_ROW_H))
                    .pl(px(8.))
                    .pr(px(12.))
                    .cursor_pointer();
                let selected = row.path() == active;
                let mut line = crate::ui::TreeLine {
                    rows: viewport.rows.clone(),
                    index: viewport.index(ix),
                    selected,
                    counts: width >= 310.,
                    open: false,
                    totals: self.diff.totals.complete,
                    badge: None,
                };
                let el = match row {
                    TreeRow::Dir(dir) => {
                        let open = !self.diff.tree_collapsed.contains(&dir.path);
                        let path = dir.path.clone();
                        line.open = open;
                        base.aria_label(dir.label.clone())
                            .aria_expanded(open)
                            .aria_description(format!(
                                "{}, {}",
                                dir.path,
                                crate::logic::text::counted(dir.file_count, "file")
                            ))
                            .tooltip(tooltip(dir.path.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.diff.tree_collapsed.remove(&path) {
                                    this.diff.tree_collapsed.insert(path.clone());
                                }
                                cx.notify();
                            }))
                    }
                    TreeRow::File(file) => {
                        let index = file.index;
                        let mut title = file.title();
                        line.badge = self.review_status().and_then(|status| {
                            let mark = status.files.get(index)?;
                            if mark.outdated.iter().any(|s| s == jiji_core::review::HUMAN) {
                                Some(IconName::CircleAlert)
                            } else {
                                mark.reviewed_by(jiji_core::review::HUMAN)
                                    .then_some(IconName::Check)
                            }
                        });
                        if file.has_conflict {
                            title.push_str(" · Conflict");
                        }
                        match line.badge {
                            Some(IconName::Check) => title.push_str(" · Reviewed"),
                            Some(IconName::CircleAlert) => title.push_str(" · Review outdated"),
                            _ => {}
                        }
                        base.aria_label(file.name.clone())
                            .aria_description(title.clone())
                            .tooltip(tooltip(title))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, _, _| {
                                    this.press_edits(Some(index), e.position)
                                }),
                            )
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.jump_to_file(index, cx)),
                            )
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                    cx.stop_propagation();
                                    this.open_tree_menu(index, event.position, window, cx);
                                }),
                            )
                    }
                }
                .child(tree_line(line));
                let el = if selected {
                    el.bg(t.accent_dim).child(lead_bar(cx))
                } else {
                    el.hover(|style| style.bg(t.bg_hover))
                };
                // A press anywhere on a row hands the tree the keys.
                let (focus, key) = (self.diff.tree_focus.clone(), row.path().to_owned());
                el.on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, _, window, cx| {
                        window.focus(&focus, cx);
                        this.diff.tree_cursor = Some(key.clone());
                        cx.notify();
                    }),
                )
            })
            .collect()
    }

    /// The find controls occupy the header's existing space. Enter and
    /// Shift-Enter cycle, Escape restores the change details.
    fn render_find_bar(&mut self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let (current, count) = self.surface.read(cx).find_position();
        let typed = !self.diff.find_input.read(cx).is_empty();
        let (position, spoken) = match (typed, count) {
            (false, _) => (String::new(), String::new()),
            (true, 0) if self.surface.read(cx).search_status().is_some() => (
                "…".to_owned(),
                self.surface.read(cx).search_status().unwrap().to_owned(),
            ),
            (true, 0) => ("0/0".to_owned(), "No matches".to_owned()),
            (true, count) => (
                format!("{}/{count}", current + 1),
                format!("Match {} of {count}", current + 1),
            ),
        };
        let nav = |id: &'static str, glyph: IconName, tip: &'static str, enabled: bool| {
            icon_btn(id, glyph)
                .size(22., 12.)
                .disabled(!enabled)
                .tooltip(tip)
        };
        let focused = self.diff.find_input.read(cx).is_focused(window);
        h_flex()
            .id("find-bar")
            .debug_selector(|| "find-bar".into())
            .role(gpui::Role::Search)
            .aria_label("Find in diff")
            .key_context("FindBar")
            .w_full()
            .min_w_0()
            .gap(px(4.))
            .h(px(25.))
            .pl(px(7.))
            .pr(px(2.))
            .bg(t.bg_well)
            .rounded(px(RADIUS_S))
            .border_1()
            .border_color(if focused { t.accent } else { t.border1 })
            .child(icon(IconName::Search, 12., t.text3))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .ml(px(3.))
                    .flex()
                    .text_size(px(TEXT_M))
                    .line_height(px(20.))
                    .child(self.diff.find_input.clone()),
            )
            .child(
                div()
                    .id("find-position")
                    .status(spoken)
                    .flex_shrink_0()
                    .min_w(px(28.))
                    .text_size(px(TEXT_XS))
                    .text_color(if typed && count == 0 { t.warn } else { t.text3 })
                    .child(position),
            )
            .child(
                nav(
                    "find-prev",
                    IconName::ArrowUp,
                    "Previous match (⇧↩)",
                    count > 0,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.surface
                        .update(cx, |surface, cx| surface.find_step(-1, cx));
                    cx.notify();
                })),
            )
            .child(
                nav(
                    "find-next",
                    IconName::ArrowDown,
                    "Next match (↩)",
                    count > 0,
                )
                .on_click(cx.listener(|this, _, _, cx| {
                    this.surface
                        .update(cx, |surface, cx| surface.find_step(1, cx));
                    cx.notify();
                })),
            )
            .child(
                nav("find-close", IconName::Close, "Close (esc)", true)
                    .on_click(cx.listener(|this, _, window, cx| this.close_find(window, cx))),
            )
    }

    /// Loading: the shape of a diff, still.
    fn render_skeleton(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let mut el = v_flex().gap(px(9.)).p(px(16.));
        for width in [0.42, 0.78, 0.66, 0.84, 0.51, 0.7] {
            el = el.child(
                div()
                    .h(px(10.))
                    .w(gpui::relative(width))
                    .rounded(px(3.))
                    .bg(t.bg_hover),
            );
        }
        crate::ui::motion::breathing("diff-skeleton", el)
    }

    fn render_clean_copy(&self, cx: &mut Context<Self>) -> Div {
        let state = all_clear(
            "Working copy is clean",
            "Edit files in this workspace to see your changes here.",
            cx,
        )
        .debug_selector(|| "clean-working-copy".into());
        let model = self.app.read(cx);
        let Some(editor) = model.editor_choices().into_iter().next() else {
            return state;
        };
        let app = self.app.clone();
        let path = self.snapshot.repo_path.clone();
        state.child(
            div().mt(px(16.)).child(
                btn("clean-open-editor", format!("Open in {}", editor.label))
                    .icon(IconName::Code)
                    .tooltip(format!("Open {path} in {}", editor.label))
                    .on_click(move |_, _, cx| {
                        app.update(cx, |model, cx| {
                            model.open_in_editor(editor.id, path.clone(), None, cx)
                        });
                    }),
            ),
        )
    }

    /// The diff pane for a merge that changes nothing of its own: an
    /// empty diff here is the merge having gone cleanly, and reads as
    /// nothing having happened unless it is said. What the merge brought
    /// in is its diff against the first parent, one press away where the
    /// view can tell which parent that is.
    fn render_clean_merge(&self, merge: &GraphNode, cx: &mut Context<Self>) -> Div {
        let state = empty_state(
            IconName::GitMerge,
            "Clean merge",
            "Its parents went together without a conflict, so the merge changes nothing itself.",
            None,
            cx,
        )
        .debug_selector(|| "clean-merge".into());
        let Some(first) = drawn_first_parent(merge).map(str::to_owned) else {
            return state;
        };
        let name = find_node(&self.snapshot, &first)
            .map(|first| parent_name(&self.snapshot, first))
            .unwrap_or_else(|| short_id(&first, 4).to_owned());
        state.child(
            div()
                .mt(px(16.))
                .debug_selector(|| "clean-merge-compare".into())
                .child(
                    btn("clean-merge-compare", "Compare with first parent")
                        .tooltip(format!("Show what the merge brought into {name}"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.set_compare(CompareMode::Change(first.clone()), cx)
                        })),
                ),
        )
    }

    /// A layout change can remove the control that owned the keys. In a
    /// full-width workbench the diff is also the default when returning
    /// from another section. Editors and search fields keep their focus.
    fn focus_visible_pane(
        &self,
        files: bool,
        code: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let collapsed = self.app.read(cx).graph_collapsed;
        if !collapsed && files && code {
            return;
        }
        let surface = self.surface.focus_handle(cx);
        let left_graph = collapsed
            && (self.navigation_focus.contains_focused(window, cx)
                || self.divider_focus.is_focused(window));
        let left_tree = !files
            && (self.diff.tree_focus.is_focused(window)
                || self.diff.tree_divider.is_focused(window));
        if left_graph
            || left_tree
            || (!code && surface.is_focused(window))
            || (collapsed && code && self.focus.is_focused(window))
        {
            window.focus(if code { &surface } else { &self.focus }, cx);
        }
    }

    pub(super) fn render_diff_pane(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> (AnyElement, Option<(f32, AnyElement)>) {
        let t = theme(cx);
        let (range, node) = self.subject(cx);
        let Some(node_id) = node else {
            self.focus_visible_pane(false, false, window, cx);
            return (self.render_inspector(window, cx).into_any_element(), None);
        };
        let picks = self.split_picks();
        let review = self
            .review_status()
            .filter(|_| self.header.tray == super::header::Tray::None);
        self.surface.update(cx, |surface, cx| {
            surface.set_review(review, cx);
            surface.set_picks(picks, cx);
        });
        let root = range
            .as_ref()
            .and_then(|ids| ids.last())
            .unwrap_or(&node_id);
        let current = self.diff.current().cloned();
        // What the body renders. While a switch's fetch is in flight the
        // previous diff stays on screen (dimmed) instead of blanking to
        // the skeleton; the skeleton appears only when the fetch outlasts
        // the slow timer or nothing has loaded yet. An error clears the
        // surface — except mid-refetch of the same comparison.
        let displayed = if self.diff.error.is_some() || current.is_some() {
            current.clone()
        } else if self.diff.slow {
            None
        } else {
            self.diff.loaded.as_ref().map(|(_, diff)| diff.clone())
        };
        let over = if range.is_none() {
            self.render_file_panel(window, cx)
                .or_else(|| self.render_annotate(window, cx))
                .or_else(|| self.render_evolution(window, cx))
        } else {
            None
        };
        let covered = over.is_some();
        let files = displayed.as_ref().map_or(0, |diff| diff.files.len());
        let tree = self.diff.placement(
            self.diff_width,
            files,
            covered,
            self.app.read(cx).graph_collapsed,
        );
        self.focus_visible_pane(tree.visible(), !covered && files > 0, window, cx);
        let find = (self.diff.find_open && !covered)
            .then(|| self.render_find_bar(window, cx).into_any_element());
        let header = self.render_change_header(root, tree, find, window, cx);
        let node = crate::logic::inspect::find_node(&self.snapshot, &node_id);

        let body: AnyElement = match &displayed {
            Some(diff) if diff.files.is_empty() => {
                let compared = self
                    .diff
                    .want
                    .as_ref()
                    .is_some_and(|want| want.from.is_some());
                // A merge's own diff, against its parents put together.
                let own_diff = range.is_none() && !compared;
                let merge = node.filter(|node| own_diff && is_clean_merge(node));
                let state = match merge {
                    Some(merge) => self.render_clean_merge(merge, cx),
                    None if own_diff
                        && node.is_some_and(|node| {
                            node.kind == NodeKind::WorkingCopy
                                && node.is_empty
                                && !node.has_conflict
                        }) =>
                    {
                        self.render_clean_copy(cx)
                    }
                    None => empty_state(
                        IconName::Commit,
                        "No file changes",
                        if range.is_some() {
                            "Nothing differs across this selection — its changes cancel out."
                        } else if compared {
                            "Nothing differs between these two changes."
                        } else if node.is_some_and(|node| node.is_empty) {
                            "This change is empty — nothing differs from its parent."
                        } else {
                            "Nothing differs from the parent tree."
                        },
                        None,
                        cx,
                    ),
                };
                v_flex()
                    .size_full()
                    .children(self.render_review(cx))
                    .child(div().flex_1().min_h_0().child(state))
                    .into_any_element()
            }
            Some(diff) => {
                let mut el = v_flex()
                    .size_full()
                    .children(self.render_review(cx))
                    .child(div().flex_1().min_h_0().child(self.surface.clone()));
                if let Some(bar) = self.page_status(diff, cx) {
                    el = el.child(bar);
                }
                if diff.truncated {
                    el = el.child(
                        div()
                            .flex_shrink_0()
                            .px(px(16.))
                            .py(px(6.))
                            .border_t_1()
                            .border_color(t.border2)
                            .text_size(px(TEXT_S))
                            .text_color(t.text3)
                            .child(
                                "File list truncated — this change touches more files than Jiji renders",
                            ),
                    );
                }
                el.into_any_element()
            }
            None if self.diff.error.is_some() => div()
                .size_full()
                .child(empty_state(
                    IconName::DiffUnified,
                    "Couldn’t load this diff",
                    "Retry to load the file changes.",
                    None,
                    cx,
                ))
                .into_any_element(),
            None => self.render_skeleton(cx).into_any_element(),
        };

        let mut surface_area = div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_row()
            .child(bounds_probe(self.diff.bounds.clone()));
        let mut below = None;
        let (size, _, _) = self.tree_size(tree);
        let viewport = match tree {
            FileTree::Below => size,
            FileTree::Beside => self.workbench_height,
            _ => 0.,
        };
        if self.diff.tree_viewport != viewport {
            self.diff.tree_viewport = viewport;
            self.diff.tree_revealed = None;
        }
        if tree == FileTree::Below {
            let panel = v_flex()
                .w_full()
                .h(px(size + 1.))
                .flex_shrink_0()
                .child(self.tree_divider(tree, window, cx))
                .child(div().flex_1().min_h_0().child(self.render_tree(
                    tree,
                    self.shown_width(),
                    window,
                    cx,
                )));
            below = Some((size + 1., panel.into_any_element()));
        } else if tree == FileTree::Beside {
            surface_area = surface_area
                .child(
                    div()
                        .w(px(size))
                        .flex_shrink_0()
                        .h_full()
                        .child(self.render_tree(tree, size, window, cx)),
                )
                .child(self.tree_divider(tree, window, cx));
        }
        let right = div()
            .debug_selector(|| "diff-viewport".into())
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(body);
        surface_area = surface_area.child(right);
        let surface_area = match over {
            Some(pane) => pane,
            None => surface_area.into_any_element(),
        };

        let mut pane = v_flex().size_full().child(header);
        if self.diff.ignore_whitespace && !covered {
            pane = pane.child(
                h_flex()
                    .px(px(12.))
                    .py(px(4.))
                    .gap(px(8.))
                    .bg(t.accent_dim)
                    .text_size(px(TEXT_XS))
                    .text_color(t.accent_strong)
                    .child("Ignoring whitespace · Read only")
                    .child(
                        btn("show-whitespace", "Show all changes")
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.diff.ignore_whitespace = false;
                                this.sync_diff(cx);
                                cx.notify();
                            })),
                    ),
            );
        }
        if let Some(error) = &self.diff.resolve_error {
            pane = pane.child(
                div()
                    .id("resolve-error")
                    .alert(error.clone())
                    .flex_shrink_0()
                    .px(px(16.))
                    .py(px(6.))
                    .text_size(px(TEXT_S))
                    .text_color(t.danger)
                    .bg(Theme::fade(t.danger, 0.08))
                    .border_b_1()
                    .border_color(t.border2)
                    .child(error.clone()),
            );
        }
        if let Some(error) = &self.diff.error {
            pane = pane.child(
                h_flex()
                    .id("diff-error")
                    .flex_shrink_0()
                    .gap(px(8.))
                    .px(px(16.))
                    .py(px(6.))
                    .text_size(px(TEXT_S))
                    .text_color(t.danger)
                    .bg(Theme::fade(t.danger, 0.08))
                    .border_b_1()
                    .border_color(t.border2)
                    .child(icon(IconName::Conflicts, 14., t.danger))
                    .child(
                        div()
                            .id("diff-error-text")
                            .alert(error.clone())
                            .flex_1()
                            .min_w_0()
                            .child(error.clone()),
                    )
                    .child(
                        div()
                            .id("diff-retry")
                            .role(gpui::Role::Button)
                            .aria_label("Retry")
                            .tabbable(cx)
                            .flex_shrink_0()
                            .px(px(6.))
                            .rounded(px(RADIUS_S))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(t.text1)
                            .cursor_pointer()
                            .hover(|style| style.bg(t.bg_hover))
                            .on_click(cx.listener(|this, _, _, cx| this.retry_diff(cx)))
                            .child("Retry"),
                    ),
            );
        }
        (pane.child(surface_area).into_any_element(), below)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::CommandError;
    use futures::{channel::oneshot, FutureExt as _};

    #[gpui::test]
    fn starting_a_drag_retires_the_early_preview(cx: &mut gpui::TestAppContext) {
        use gpui::{Modifiers, MouseButton::Left, VisualTestContext};

        let dir = crate::testing::scratch("diff-press-drag");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        let window = cx.add_window(crate::shell::Shell::new);
        cx.run_until_parked();
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let from = cx.debug_bounds("graph-row-mvkortsq").unwrap().center();
        let to = cx.debug_bounds("graph-row-lwnouzpy").unwrap().center();
        let none = Modifiers::none();
        cx.simulate_mouse_move(from, None, none);
        cx.simulate_mouse_down(from, Left, none);
        assert!(view.read_with(&cx, |v, _| v.diff.press.is_some()));
        cx.simulate_mouse_move(to, Left, none);
        assert!(view.read_with(&cx, |v, _| v.drag.active && v.diff.press.is_none()));
        cx.simulate_keystrokes("escape");
        cx.simulate_mouse_up(to, Left, none);
        cx.run_until_parked();
        model.read_with(&cx, |m, _| {
            assert_eq!(m.ui().selected_node.as_deref(), Some("ktpqsmxw"));
            assert!(m.ui().last_mutation.is_none());
        });
    }

    #[gpui::test]
    fn render_and_the_waiter_can_deliver_the_current_read_only_once(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("diff-ready");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(crate::shell::Shell::new);
        cx.run_until_parked();
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        let (send, recv) = oneshot::channel();
        let pending = cx
            .executor()
            .spawn(async move { recv.await.unwrap() })
            .shared();
        let late = || Err(CommandError::new("test", "late result"));
        let (seq, diff) = view.update(cx, |view, cx| {
            let (_, diff) = view.diff.loaded.take().unwrap();
            let seq = view.diff.seq;
            view.diff.pending = Some(pending);
            view.deliver_diff(seq - 1, late(), cx);
            view.use_ready_diff(cx);
            assert!(view.diff.pending.is_some());
            assert!(view.diff.error.is_none());
            assert!(!view.diff.fresh());
            (seq, diff)
        });
        assert!(send.send(Ok(Prepared::new(diff.clone()))).is_ok());
        cx.run_until_parked();
        view.update(cx, |view, cx| {
            view.use_ready_diff(cx);
            assert!(view.diff.pending.is_none());
            assert!(view.diff.fresh());
            assert!(Arc::ptr_eq(&view.diff.loaded.as_ref().unwrap().1, &diff));
            view.deliver_diff(seq, late(), cx);
            assert!(view.diff.error.is_none());
        });
    }
}
