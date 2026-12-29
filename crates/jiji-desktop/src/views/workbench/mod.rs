//! The workbench. The graph and changed files share one resizable column
//! by default. ⌘⇧B puts both away so the diff reads at full width.

mod annotate;
mod diffpane;
mod dnd;
mod evolution;
mod file_panel;
mod graph;
mod header;
mod inspector;
mod motion;
mod review;

pub use graph::VIEW_PRESETS;

use std::cell::Cell;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    actions, div, prelude::*, px, App, Bounds, ClickEvent, Context, CursorStyle, Entity,
    FocusHandle, Focusable, KeyBinding, MouseButton, MouseMoveEvent, Pixels, ScrollHandle,
    Subscription, Window,
};
use jiji_core::snapshot::RepoSnapshot;

use crate::app::{app, AppEvent, AppModel, UiIntent, WorkbenchMode};
use crate::diff::model::CODE_SIZE;
use crate::logic::graph::{
    build_focus_model, build_graph_model, node_row_height, resolve_focused_workstream, FocusModel,
    GraphModel, GraphRow, RowDensity, ELISION_ROW_HEIGHT,
};
use crate::logic::inspect::{find_node, is_ancestor, stack_position, CompareMode};
use crate::shell::Dismiss;
use crate::store::SavedView;
use crate::theme::{RAIL_W, STATUSBAR_H, TITLEBAR_H, TOOLBAR_H};
use crate::ui::splitter::{self, moved, splitter, Narrower, Narrowest, Wider, Widest, STEP};
use crate::ui::{bounds_probe, v_flex, PopoverState, TextInput};

actions!(
    workbench,
    [
        ToggleReview,
        InspectFile,
        SaveFile,
        NextUnreviewed,
        AddLineNote,
        ExtendNext,
        ExtendPrevious,
        SelectNext,
        SelectPrevious,
        PageNext,
        PagePrevious,
        SelectFirst,
        SelectLast,
        /// jj's own name for the working copy: jump back to it from
        /// anywhere in history.
        GoToWorkingCopy,
        GraphMode,
        FocusMode,
        LargerDiffText,
        SmallerDiffText,
        ResetDiffText,
        /// ⌘↵ in a tray: confirm it.
        TrayConfirm,
        /// ↵ in a tray whose list is the whole decision.
        TrayEnter,
        TrayUp,
        TrayDown,
        /// Space in a tray's list that takes several picks: mark the
        /// current row, or unmark it.
        TrayMark,
        ScrubOlder,
        ScrubNewer,
        WidenOlder,
        WidenNewer,
    ]
);

pub fn bind_keys(cx: &mut App) {
    annotate::bind_keys(cx);
    diffpane::bind_keys(cx);
    splitter::bind_keys(cx);
    // Bare keys belong to the workbench only while nothing is being typed.
    let bare = Some("Workbench && !TextInput");
    // Page and Home/End travel the selection while the graph has focus;
    // anywhere else they keep scrolling the diff.
    let graph = Some("GraphPane && !TextInput");
    use crate::shortcuts::NativeBindings as _;
    cx.bind_shortcuts([
        crate::shortcuts::binding(cx, "cmd-shift-i", InspectFile, bare),
        KeyBinding::new("cmd-s", SaveFile, Some("FileEditor")),
        crate::shortcuts::binding(cx, "cmd-shift-r", ToggleReview, bare),
        crate::shortcuts::binding(cx, "cmd-shift-u", NextUnreviewed, bare),
        crate::shortcuts::binding(cx, "cmd-shift-l", AddLineNote, bare),
        KeyBinding::new("down", SelectNext, bare),
        KeyBinding::new("up", SelectPrevious, bare),
        crate::shortcuts::binding(cx, "j", SelectNext, bare),
        crate::shortcuts::binding(cx, "k", SelectPrevious, bare),
        KeyBinding::new("shift-down", ExtendNext, graph),
        KeyBinding::new("shift-up", ExtendPrevious, graph),
        KeyBinding::new("pagedown", PageNext, graph),
        KeyBinding::new("pageup", PagePrevious, graph),
        KeyBinding::new("home", SelectFirst, graph),
        KeyBinding::new("end", SelectLast, graph),
        crate::shortcuts::binding(cx, "@", GoToWorkingCopy, bare),
        crate::shortcuts::binding(cx, "g", GraphMode, bare),
        crate::shortcuts::binding(cx, "w", FocusMode, bare),
        KeyBinding::new("cmd-=", LargerDiffText, Some("Workbench")),
        KeyBinding::new("cmd-+", LargerDiffText, Some("Workbench")),
        KeyBinding::new("cmd-shift-=", LargerDiffText, Some("Workbench")),
        KeyBinding::new("cmd--", SmallerDiffText, Some("Workbench")),
        KeyBinding::new("cmd-0", ResetDiffText, Some("Workbench")),
        // The evolution pane's timeline; free keys while it is closed.
        KeyBinding::new("left", ScrubOlder, bare),
        KeyBinding::new("right", ScrubNewer, bare),
        KeyBinding::new("shift-left", WidenOlder, bare),
        KeyBinding::new("shift-right", WidenNewer, bare),
        KeyBinding::new("cmd-enter", TrayConfirm, Some("Tray")),
        KeyBinding::new("enter", TrayEnter, Some("Tray && !TextInput")),
        KeyBinding::new("up", TrayUp, Some("Tray")),
        KeyBinding::new("down", TrayDown, Some("Tray")),
        KeyBinding::new("space", TrayMark, Some("DestList")),
    ]);
}

const GRAPH_MIN: f32 = 320.;
const GRAPH_MAX: f32 = 760.;
const GRAPH_INITIAL: f32 = 400.;
const GRAPH_PAD_Y: f32 = 4.;
/// The diff never gets less than this, however the graph pane is dragged.
const DIFF_MIN: f32 = 320.;

/// The lens picker's panel state.
struct ViewMenu {
    completions: jiji_core::completion::RevsetIndex,
    index_request: u64,
    suggestion: usize,
    expanding: bool,
    popover: PopoverState,
    busy: bool,
    error: Option<String>,
    /// Naming the typed revset as a saved view.
    saving: bool,
    /// The saved view being renamed, by its current name.
    renaming: Option<String>,
    revset: Entity<TextInput>,
    name: Entity<TextInput>,
    rename: Entity<TextInput>,
    saved: Vec<SavedView>,
}

/// The comparison on the diff surface, as far as the graph needs it: what
/// is shown, and what it is measured from.
#[derive(Clone, Debug, PartialEq, Default)]
pub struct ShownDiff {
    pub id: String,
    pub from: Option<String>,
}

pub struct WorkbenchView {
    graph: crate::ui::Pane<Self>,
    app: Entity<AppModel>,
    focus: FocusHandle,
    navigation_focus: FocusHandle,
    graph_focus: FocusHandle,
    divider_focus: FocusHandle,
    snapshot: Arc<RepoSnapshot>,
    model: Rc<GraphModel>,
    /// The focus lane's model and the workstream it was built for.
    focus_model: Option<(String, Rc<FocusModel>)>,
    mode: WorkbenchMode,
    density: RowDensity,
    scroll: ScrollHandle,
    /// None follows the window until the divider is moved.
    graph_width: Option<f32>,
    graph_viewport: f32,
    workbench_width: f32,
    workbench_height: f32,
    resizing: bool,
    bounds: Rc<Cell<Bounds<Pixels>>>,
    /// The diff pane's width this frame: what the change header's facts
    /// and verbs, and the file tree, give way to.
    diff_width: f32,
    /// The selection the scroller last brought into view.
    revealed: Option<String>,
    /// Rows moving to where the last rewrite put them, while they move.
    motion: Option<motion::Motion>,
    view_menu: ViewMenu,
    /// What the diff surface currently measures (set by the diff pane).
    shown: Option<ShownDiff>,
    /// How the diff surface compares selections (parent, trunk, base, or a
    /// pinned change).
    compare: CompareMode,
    surface: Entity<crate::diff::view::DiffSurface>,
    diff: diffpane::DiffState,
    review: review::Review,
    file_panel: file_panel::FilePanel,
    header: header::HeaderState,
    inspector: inspector::InspectorState,
    annotate: annotate::AnnotateState,
    evolution: evolution::EvolutionState,
    drag: dnd::DragState,
    /// How the rows answer the drag or plan in progress, set per frame.
    washes: dnd::Washes,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for WorkbenchView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl WorkbenchView {
    pub(super) fn initial_focus(&self, cx: &App) -> FocusHandle {
        // A visitor can use X immediately on the selected working copy.
        let model = self.app.read(cx);
        if model.is_demo(&self.snapshot.repo_path) && !model.graph_collapsed {
            self.graph_focus.clone()
        } else {
            self.focus.clone()
        }
    }

    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let app = app(window, cx);
        let model = app.read(cx);
        let snapshot = model
            .snapshot()
            .cloned()
            .expect("the workbench renders only with a snapshot");
        // A switch may leave the outgoing entity alive through this event
        // turn. It must neither read the new tab nor take its pending jump.
        let owner = model.view_key();
        let mode = match model.store.pref::<String>("workbench.view").as_deref() {
            Some("focus") => WorkbenchMode::Focus,
            _ => WorkbenchMode::Graph,
        };
        let density = match model.store.pref::<String>("workbench.density").as_deref() {
            Some("classic") => RowDensity::Classic,
            _ => RowDensity::Compact,
        };
        let graph_width = model
            .store
            .pref::<f32>("pane.graph")
            .filter(|width| (GRAPH_MIN..=GRAPH_MAX).contains(width));
        let saved = model.store.saved_views(&snapshot.repo_path);
        let layout = match model.store.pref::<String>("diff.layout").as_deref() {
            Some("split") => crate::app::DiffLayout::Split,
            _ => crate::app::DiffLayout::Unified,
        };
        let revset = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Revset")
                .placeholder("e.g. mine() & description(\"wip\")")
        });
        let name = cx.new(|cx| TextInput::new(window, cx).placeholder("Name this view"));
        let rename = cx.new(|cx| TextInput::new(window, cx).placeholder("View name"));

        let surface = cx.new(|cx| {
            crate::diff::view::DiffSurface::new(layout == crate::app::DiffLayout::Split, cx)
        });
        let find_input = cx.new(|cx| TextInput::new(window, cx).placeholder("Find in diff"));
        let header = header::HeaderState::new(window, cx);
        let inspector = inspector::InspectorState::new(window, cx);

        let mut subscriptions = vec![
            cx.subscribe_in(&surface, window, |this, _, event, window, cx| {
                this.on_diff_event(event, window, cx)
            }),
            cx.subscribe_in(&find_input, window, |this, _, event, window, cx| {
                this.on_find_input(event, window, cx)
            }),
            cx.observe_in(&app, window, move |this, app, window, cx| {
                if app.read(cx).view_key() == owner {
                    this.sync(window, cx);
                    cx.notify();
                }
            }),
            cx.subscribe_in(
                &app,
                window,
                move |this, app, event: &AppEvent, window, cx| {
                    if *event == AppEvent::Intent && app.read(cx).view_key() == owner {
                        this.take_intents(window, cx);
                    }
                },
            ),
            cx.subscribe_in(&revset, window, |this, _, event, window, cx| {
                match event {
                    crate::ui::InputEvent::Submit => this.apply_revset(window, cx),
                    crate::ui::InputEvent::Change => {
                        this.view_menu.suggestion = 0;
                        this.view_menu.error = None;
                    }
                    crate::ui::InputEvent::Cancel => this.view_menu.popover.close(window, cx),
                    _ => {}
                }
                cx.notify();
            }),
            cx.subscribe_in(&name, window, |this, _, event, _, cx| {
                match event {
                    crate::ui::InputEvent::Submit => this.commit_save_view(cx),
                    crate::ui::InputEvent::Cancel => this.view_menu.saving = false,
                    _ => {}
                }
                cx.notify();
            }),
            cx.subscribe_in(&rename, window, |this, _, event, _, cx| {
                match event {
                    crate::ui::InputEvent::Submit => this.commit_rename_view(cx),
                    crate::ui::InputEvent::Cancel => this.view_menu.renaming = None,
                    _ => {}
                }
                cx.notify();
            }),
        ];
        for (which, input) in header.inputs().into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, _, event, window, cx| this.on_header_input(which, event, window, cx),
            ));
        }
        subscriptions.push(
            cx.subscribe_in(&inspector.rename, window, |this, _, event, _, cx| {
                this.on_inspector_input(event, cx)
            }),
        );
        // Switching section or tab drops this view (the shell rebuilds its
        // content on navigation), and an editor open in it goes too: its
        // text is kept as the change's draft, as it is on every other way
        // out of the editor.
        subscriptions.push(cx.on_release(|this, cx| this.keep_open_draft(cx)));
        let evolution = evolution::EvolutionState::new(layout == crate::app::DiffLayout::Split, cx);
        subscriptions.push(
            cx.subscribe_in(&evolution.surface, window, |this, _, event, _, cx| {
                this.on_evolution_event(event, cx)
            }),
        );
        let mut this = Self {
            graph: crate::ui::Pane::new(cx, |this, window, cx| {
                // The row hitboxes belong to this rendering of the graph.
                // Keep them when GPUI reuses the previous frame.
                this.drag.rows.borrow_mut().clear();
                this.render_graph_pane(this.shown_width(), window, cx)
                    .into_any_element()
            }),
            drag: dnd::DragState::default(),
            washes: dnd::Washes::default(),
            annotate: annotate::AnnotateState::new(cx),
            evolution,
            inspector,
            surface,
            review: review::Review::new(window, cx),
            file_panel: file_panel::FilePanel::new(window, cx),
            diff: diffpane::DiffState::new(
                layout,
                find_input,
                cx.focus_handle().tab_stop(true),
                cx.focus_handle().tab_stop(true),
                &app.read(cx).store,
            ),
            header,
            model: Rc::new(build_graph_model(&snapshot)),
            snapshot,
            app,
            focus: cx.focus_handle(),
            navigation_focus: cx.focus_handle(),
            // The graph is one stop: its arrows travel the selection.
            graph_focus: cx.focus_handle().tab_stop(true),
            divider_focus: cx.focus_handle().tab_stop(true),
            focus_model: None,
            mode,
            density,
            scroll: ScrollHandle::new(),
            graph_width,
            graph_viewport: 0.,
            workbench_width: 0.,
            workbench_height: 0.,
            resizing: false,
            bounds: Rc::default(),
            diff_width: f32::INFINITY,
            revealed: None,
            motion: None,
            view_menu: ViewMenu {
                completions: jiji_core::completion::RevsetIndex::builtins(),
                index_request: 0,
                suggestion: 0,
                expanding: false,
                popover: PopoverState::new(cx),
                busy: false,
                error: None,
                saving: false,
                renaming: None,
                revset,
                name,
                rename,
                saved,
            },
            shown: None,
            compare: CompareMode::Parent,
            _subscriptions: subscriptions,
        };
        this.sync(window, cx);
        let store = &this.app.read(cx).store;
        let wrap = store.pref("diff.wrap").unwrap_or(false);
        let size = store
            .pref("diff.font_size")
            .unwrap_or(CODE_SIZE)
            .clamp(10, 24);
        this.set_text_layout(wrap, size, cx);
        this.take_intents(window, cx);
        this
    }

    /// Re-derive the graph and the current workstream's focus lane.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let model = self.app.read(cx);
        let Some(snapshot) = model.snapshot().cloned() else {
            return;
        };
        let focused = model.ui().focused_workstream.clone();
        if !Arc::ptr_eq(&snapshot, &self.snapshot) {
            if snapshot.repo_path != self.snapshot.repo_path {
                self.view_menu.saved = model.store.saved_views(&snapshot.repo_path);
            }
            // A confirmation describes one operation's files and bookmarks.
            if matches!(self.header.tray, header::Tray::Confirm(_) | header::Tray::Absorb)
                && snapshot.operations.first().map(|op| &op.id)
                    != self.snapshot.operations.first().map(|op| &op.id)
            {
                self.close_tray(window, cx);
            }
            self.refresh_split_selection(&snapshot);
            let model = Rc::new(build_graph_model(&snapshot));
            // A rewrite moves the rows it moved, unless motion is reduced.
            self.motion = (self.mode == WorkbenchMode::Graph && !cx.reduce_motion())
                .then(|| {
                    motion::Motion::between(
                        (&self.snapshot, &self.model),
                        (&snapshot, &model),
                        self.density,
                        cx.background_executor().now(),
                    )
                })
                .flatten();
            self.model = model;
            self.snapshot = snapshot;
            self.drop_gone_picks();
            self.merge_snapshot_changed(window, cx);
            self.focus_model = None;
            // Rows moved under the selection: bring it back into view.
            self.revealed = None;
        }
        let lane = resolve_focused_workstream(&self.snapshot, focused.as_deref());
        match (self.mode, lane) {
            (WorkbenchMode::Focus, Some(lane)) => {
                if self.focus_model.as_ref().map(|(id, _)| id) != Some(&lane.id) {
                    if self.focus_model.is_some() {
                        self.scroll.set_offset(Default::default());
                    }
                    self.focus_model = Some((
                        lane.id.clone(),
                        Rc::new(build_focus_model(&self.snapshot, lane)),
                    ));
                    self.revealed = None;
                }
            }
            _ => self.focus_model = None,
        }
        self.sync_header(window, cx);
        self.sync_diff(cx);
        self.sync_file_panel(cx);
        self.sync_annotate(cx);
        self.sync_evolution(cx);
    }

    fn row_height(&self, row: &GraphRow) -> f32 {
        match row {
            GraphRow::Node(_) => node_row_height(self.density),
            GraphRow::Elision(_) => ELISION_ROW_HEIGHT,
        }
    }

    /// Scroll the graph the least distance that puts a change's row fully
    /// in view.
    fn reveal(&mut self, id: &str) {
        let Some(model) = self.visible_graph() else {
            return;
        };
        let Some((index, _)) = model.row_of(&self.snapshot, id) else {
            return;
        };
        let tops = model.tops(self.density);
        let offset = self.focus_model.as_ref().map_or(GRAPH_PAD_Y, |(_, focus)| {
            graph::focus_offset(index >= focus.base_from)
        });
        let top = offset + tops[index];
        let bottom = offset + tops[index + 1];
        let viewport = self.graph_viewport;
        let mut offset = self.scroll.offset();
        let start: f32 = (-offset.y).into();
        let next = if top < start {
            if index == 0 {
                0.
            } else {
                top
            }
        } else if bottom > start + viewport {
            bottom - viewport
        } else {
            return;
        };
        offset.y = px(-next);
        self.scroll.set_offset(offset);
    }

    fn visible_graph(&self) -> Option<&GraphModel> {
        match self.mode {
            WorkbenchMode::Graph => Some(&self.model),
            WorkbenchMode::Focus => self.focus_model.as_ref().map(|(_, focus)| &focus.graph),
        }
    }

    /// Snapshot nodes the keyboard walks, top to bottom in the current view.
    fn walkable(&self) -> &[usize] {
        self.visible_graph().map_or(&[], GraphModel::selectable)
    }

    /// The ⇧-click range when it is still coherent, and the change the
    /// diff pane shows: the range's head (its diff runs base → head), else
    /// the single selection.
    fn subject(&self, cx: &App) -> (Option<Vec<String>>, Option<String>) {
        let ui = self.app.read(cx).ui();
        let range = ui.selected_range.clone().filter(|range| {
            ui.selected_node
                .as_ref()
                .is_some_and(|anchor| range.contains(anchor))
                && crate::logic::inspect::valid_range(&self.snapshot, range)
        });
        let node = match &range {
            Some(range) => range.first().cloned(),
            None => ui.selected_node.clone(),
        }
        .filter(|id| find_node(&self.snapshot, id).is_some());
        (range, node)
    }

    fn selected_ids(&self, cx: &App) -> HashSet<String> {
        let (range, _) = self.subject(cx);
        match range {
            Some(range) => range.into_iter().collect(),
            None => self
                .app
                .read(cx)
                .ui()
                .selected_node
                .iter()
                .cloned()
                .collect(),
        }
    }

    fn set_mode(&mut self, mode: WorkbenchMode, window: &mut Window, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.motion = None;
        self.revealed = None;
        self.scroll.set_offset(gpui::Point::default());
        let name = match mode {
            WorkbenchMode::Graph => "graph",
            WorkbenchMode::Focus => "focus",
        };
        self.app
            .update(cx, |model, _| model.store.set_pref("workbench.view", &name));
        self.sync(window, cx);
        cx.notify();
    }

    fn toggle_density(&mut self, cx: &mut Context<Self>) {
        self.set_density(
            match self.density {
                RowDensity::Compact => RowDensity::Classic,
                RowDensity::Classic => RowDensity::Compact,
            },
            cx,
        );
    }

    fn set_density(&mut self, density: RowDensity, cx: &mut Context<Self>) {
        if self.density == density {
            return;
        }
        self.density = density;
        self.motion = None;
        let name = match self.density {
            RowDensity::Compact => "compact",
            RowDensity::Classic => "classic",
        };
        self.app.update(cx, |model, _| {
            model.store.set_pref("workbench.density", &name)
        });
        self.revealed = None;
        cx.notify();
    }

    /// Route a pending intent to the part of the workbench that owns it:
    /// the view mode here, layout/tree/find to the diff pane, the plan and
    /// confirm panels to the change header.
    fn take_intents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let intent = self.app.update(cx, |model, _| {
            model.take_intent(|intent| {
                !matches!(
                    intent,
                    UiIntent::PublishSeries { .. }
                        | UiIntent::Publish { .. }
                        | UiIntent::Land { .. }
                        | UiIntent::Ship { .. }
                        | UiIntent::TakeOver { .. }
                        | UiIntent::GiveBack { .. }
                        | UiIntent::NewWorkspace { .. }
                )
            })
        });
        let Some(intent) = intent else {
            return;
        };
        match intent {
            UiIntent::OverviewLane { changes, rebase } => {
                self.sync(window, cx);
                let exact = self
                    .snapshot
                    .workstreams
                    .iter()
                    .any(|w| w.node_ids == changes);
                if !exact
                    || !crate::logic::inspect::valid_range(&self.snapshot, &changes)
                    || self.app.read(cx).ui().selected_node.as_ref() != changes.first()
                {
                    self.app.update(cx,|m,cx|m.set_error("That workstream changed or its base is hidden. Select a range in the graph to continue.",cx));
                } else {
                    self.app.update(cx, |m, cx| {
                        m.tab_mut().ui.selected_range = Some(changes);
                        cx.notify();
                    });
                    self.sync(window, cx);
                    self.open_lane_plan(rebase, window, cx);
                }
            }
            UiIntent::OpenReview(path) => {
                self.sync(window, cx);
                self.open_change_review(path, window, cx);
            }
            UiIntent::ReviewLine {
                commit,
                path,
                anchor,
            } => {
                self.compose_line(&commit, &path, anchor, window, cx);
            }
            UiIntent::View(mode) => self.set_mode(mode, window, cx),
            UiIntent::Density(density) => self.set_density(density, cx),
            UiIntent::Compare(Some(mode)) => self.set_compare(mode, cx),
            UiIntent::Layout(_)
            | UiIntent::FileTree
            | UiIntent::File(_)
            | UiIntent::Conflict(_)
            | UiIntent::Find => self.take_diff_intent(intent, window, cx),
            other => {
                // Single-change verbs act on the anchor, and their panels
                // live in the change header — which a range replaces.
                // Collapse the range so the header is there to take it.
                let ranged = self.app.read(cx).ui().selected_range.is_some();
                if ranged {
                    self.app.update(cx, |model, cx| {
                        let anchor = model.ui().selected_node.clone();
                        model.tab_mut().ui.selected_range = None;
                        model.select_node(anchor, cx);
                    });
                    self.sync(window, cx);
                }
                self.take_header_intent(other, window, cx);
            }
        }
        cx.notify();
    }

    // ── Selection ──

    /// Selecting a row also makes its workstream the current one, so the
    /// emphasis and graph move together.
    ///
    /// ⇧-click while a change in the same lane is selected extends the
    /// selection to the contiguous run between them; the diff pane renders
    /// the run as one combined diff.
    ///
    /// ⌘-click while another change is selected compares instead of
    /// selects. The diff always reads forward — when the clicked row is a
    /// descendant of the selection, the selection moves to it and the old
    /// selection becomes the base, so picking the two ends in either order
    /// shows old → new. ⌘-clicking the active compare base again returns
    /// to the parent diff.
    fn select(&mut self, id: String, modifiers: gpui::Modifiers, cx: &mut Context<Self>) {
        let selected = self.app.read(cx).ui().selected_node.clone();
        let command = modifiers.platform || modifiers.control;
        if modifiers.shift && !command && selected.is_some() {
            self.app
                .update(cx, |model, cx| model.extend_selection(id, cx));
            return;
        }
        if let Some(selected) = selected.filter(|selected| command && *selected != id) {
            let base = self.shown.as_ref().and_then(|shown| shown.from.clone());
            if base.as_deref() == Some(id.as_str()) {
                self.set_compare(CompareMode::Parent, cx);
            } else if is_ancestor(&self.snapshot, &selected, &id) {
                self.apply_selection(id, cx);
                self.set_compare(CompareMode::Change(selected), cx);
            } else {
                self.set_compare(CompareMode::Change(id), cx);
            }
            return;
        }
        self.apply_selection(id, cx);
    }

    fn apply_selection(&mut self, id: String, cx: &mut Context<Self>) {
        let stream = stack_position(&self.snapshot, &id).map(|p| p.workstream.id.clone());
        self.app.update(cx, |model, cx| {
            if let Some(stream) = stream {
                model.focus_workstream(Some(stream), cx);
            }
            model.select_node(Some(id), cx);
        });
    }

    fn focus_workstream(&mut self, id: String, cx: &mut Context<Self>) {
        self.app.update(cx, |model, cx| {
            model.focus_workstream(Some(id), cx);
            model.select_node(None, cx);
        });
    }

    /// Move the selection to the row `to` picks from the current index
    /// (`None` with nothing selected), clamped to the rows on screen.
    fn travel(&mut self, to: impl FnOnce(Option<usize>, usize) -> isize, cx: &mut Context<Self>) {
        let order = self.walkable();
        if order.is_empty() {
            return;
        }
        let selected = self.app.read(cx).ui().selected_node.as_deref();
        let index =
            selected.and_then(|id| order.iter().position(|&i| self.snapshot.nodes[i].id == id));
        let target = to(index, order.len()).clamp(0, order.len() as isize - 1) as usize;
        let id = self.snapshot.nodes[order[target]].id.clone();
        crate::headless::timing("select", &id, target);
        self.diff.navigating(&id, cx.background_executor().now());
        self.apply_selection(id, cx);
    }

    /// `delta` rows on from the selection; with nothing selected, stepping
    /// down starts at the top and stepping up at the bottom.
    fn step(&mut self, delta: isize, cx: &mut Context<Self>) {
        self.travel(
            |index, len| match index {
                Some(index) => index as isize + delta,
                None if delta > 0 => 0,
                None => len as isize - 1,
            },
            cx,
        );
    }

    fn range_edge(ui: &crate::app::TabUi) -> Option<&String> {
        let anchor = ui.selected_node.as_ref()?;
        let Some(range) = &ui.selected_range else {
            return Some(anchor);
        };
        if range.first() == Some(anchor) {
            range.last()
        } else {
            range.first()
        }
    }

    /// Extend or contract along the anchor's own stack. Crossing into
    /// another lane would silently turn a range action into a single edit.
    fn extend_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let ui = self.app.read(cx).ui();
        let Some(edge) = Self::range_edge(ui) else {
            self.step(delta, cx);
            return;
        };
        let Some(at) = crate::logic::inspect::stack_position(&self.snapshot, edge) else {
            return;
        };
        let Some(target) = at
            .index
            .checked_add_signed(delta)
            .and_then(|i| at.workstream.node_ids.get(i))
            .cloned()
        else {
            return;
        };
        let Some(anchor) = ui.selected_node.as_ref() else {
            return;
        };
        if crate::logic::inspect::extend_range(&self.snapshot, anchor, &target).is_some() {
            self.app
                .update(cx, |model, cx| model.extend_selection(target, cx));
        }
    }

    fn page_rows(&self) -> isize {
        let viewport: f32 = self.scroll.bounds().size.height.into();
        ((viewport / node_row_height(self.density)).floor() as isize - 1).max(1)
    }

    /// Esc, staged: a pane over the diff (annotate or evolution) closes
    /// back to it first, then a ⇧-click range collapses to its anchor,
    /// then a comparison on screen leaves; the next Esc clears the
    /// selection.
    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.view_menu.popover.is_open() {
            self.view_menu.popover.close(window, cx);
            cx.notify();
            return;
        }
        if self.cancel_drag(cx)
            || self.dismiss_inspector(cx)
            || self.dismiss_header(window, cx)
            || self.dismiss_file_panel(cx)
            || self.dismiss_find(window, cx)
            || self.dismiss_expanded(cx)
            || self.dismiss_review(window, cx)
        {
            return;
        }
        let comparing = self.compare != CompareMode::Parent;
        let handled = self.app.update(cx, |model, cx| {
            let ui = model.ui();
            if ui.annotate.is_some() {
                model.close_annotate(cx);
            } else if ui.evolution.is_some() {
                model.close_evolution(cx);
            } else if ui.selected_range.is_some() {
                let anchor = ui.selected_node.clone();
                model.tab_mut().ui.selected_range = None;
                model.select_node(anchor, cx);
                cx.notify();
            } else if comparing {
                return false;
            } else if ui.selected_node.is_some() {
                model.select_node(None, cx);
            } else {
                return false;
            }
            true
        });
        if handled {
            return;
        }
        if comparing {
            self.set_compare(CompareMode::Parent, cx);
        } else {
            cx.propagate();
        }
    }

    // ── The split ──

    /// How narrow and how wide the graph pane can be in this window: the
    /// diff keeps its minimum, and the graph's own gives way to it.
    fn graph_limits(&self) -> (f32, f32) {
        let available = self.workbench_width;
        let limit = if available > 0. {
            GRAPH_MAX.min((available - DIFF_MIN - 1.).max(0.))
        } else {
            GRAPH_MAX
        };
        (GRAPH_MIN.min(limit), limit)
    }

    fn shown_width(&self) -> f32 {
        let (min, max) = self.graph_limits();
        // Split needs two readable columns and two gutters. A width the
        // user picked always wins over the automatic proportions.
        let share = match self.diff.layout {
            crate::app::DiffLayout::Unified => 0.30,
            crate::app::DiffLayout::Split => 0.25,
        };
        self.graph_width
            .unwrap_or_else(|| (self.workbench_width * share).round().min(GRAPH_INITIAL))
            .clamp(min, max)
    }

    /// The divider moved from the keyboard, from where it stands on screen;
    /// the width is kept at once, as a drag's is when it ends.
    fn nudge_graph(&mut self, by: f32, cx: &mut Context<Self>) {
        let (min, max) = self.graph_limits();
        let width = moved(self.shown_width(), min, max, by).round();
        self.graph_width = Some(width);
        self.app
            .update(cx, |model, _| model.store.set_pref("pane.graph", &width));
        cx.notify();
    }

    fn drag_divider(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if !self.resizing {
            return;
        }
        if event.pressed_button != Some(MouseButton::Left) {
            self.end_resize(cx);
            return;
        }
        let left: f32 = self.bounds.get().left().into();
        let x: f32 = event.position.x.into();
        let (min, max) = self.graph_limits();
        self.graph_width = Some((x - left).round().clamp(min, max));
        cx.notify();
    }

    fn end_resize(&mut self, cx: &mut Context<Self>) {
        if !self.resizing {
            return;
        }
        self.resizing = false;
        let width = self.shown_width();
        self.app
            .update(cx, |model, _| model.store.set_pref("pane.graph", &width));
        cx.notify();
    }

    fn divider_click(&mut self, event: &ClickEvent, _: &mut Window, cx: &mut Context<Self>) {
        if event.click_count() == 2 {
            self.graph_width = None;
            self.app
                .update(cx, |model, _| model.store.clear_pref("pane.graph"));
            cx.notify();
        }
    }

    /// Right-click on the diff: what the menu offers for what is under the
    /// pointer.
    fn open_diff_menu(
        &mut self,
        position: gpui::Point<Pixels>,
        target: crate::diff::view::DiffTarget,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let selection = target.selection.clone().unwrap_or_default();
        // Only a diff read at the repository, operation and comparison on
        // screen names a file to act on. While another selection loads, or
        // after a refresh failed, the dimmed diff is an older one, and its
        // paths, hunks and conflicts would be taken for the current
        // change's: the menu is the bare surface's until they match.
        let loaded = self.diff.loaded.clone().filter(|_| {
            self.diff.fresh()
                && self.app.read(cx)
                    .snapshot()
                    .is_some_and(|snapshot| Arc::ptr_eq(snapshot, &self.snapshot))
        });
        let file = loaded.as_ref().and_then(|(_, diff)| {
            let path = target.path.as_deref()?;
            diff.files.iter().find(|file| file.path == path)
        });
        let (Some((key, _)), Some(file)) = (&loaded, file) else {
            self.app.update(cx, |model, cx| {
                model.open_surface_menu(position, &selection, cx)
            });
            return;
        };
        let line = target.line();
        // A comparison's hunks are not the change's own, and a file's
        // discard would undo the change's edits rather than the span on
        // screen: reading verbs only. Acting happens on the change's own
        // diff, one Esc away.
        let readonly = !key.editable()
            || self
                .diff
                .expanded_file()
                .and_then(|i| self.diff.current()?.files.get(i))
                .is_some_and(|expanded| expanded.path == file.path);
        let review = self
            .review_status()
            .filter(|_| self.split_picks().is_none());
        self.app.update(cx, |model, cx| {
            model.open_diff_menu(
                file,
                &key.id,
                readonly,
                review.as_deref(),
                line,
                &selection,
                position,
                cx,
            )
        });
    }
}

impl Render for WorkbenchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.use_ready_diff(cx);
        let model = self.app.read(cx);
        let collapsed = model.graph_collapsed;
        let rail = if model.sidebar_collapsed { 0. } else { RAIL_W };
        let resizing = self.resizing;
        // Measured from the window, not from last frame's layout, so the
        // header's breakpoints never trail a resize.
        self.workbench_width = f32::from(window.viewport_size().width) - rail;
        self.workbench_height = f32::from(window.viewport_size().height) - STATUSBAR_H - TITLEBAR_H;
        let width = self.shown_width();
        self.diff_width = if collapsed {
            self.graph_viewport = 0.;
            self.revealed = None;
            self.workbench_width
        } else {
            self.diff.tree_only = false;
            self.workbench_width - width - 1.
        };
        self.drag_frame(window, cx);
        if collapsed {
            self.drag.rows.borrow_mut().clear();
        }
        self.washes = self.washes();

        let mut root = div()
            .id("workbench")
            .key_context("Workbench")
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .flex()
            .flex_row()
            .on_action(cx.listener(|this, _: &LargerDiffText, _, cx| this.zoom(1, cx)))
            .on_action(cx.listener(|this, _: &SmallerDiffText, _, cx| this.zoom(-1, cx)))
            .on_action(cx.listener(|this, _: &ResetDiffText, _, cx| this.zoom(0, cx)))
            .on_action(cx.listener(|this, _: &InspectFile, _, cx| this.toggle_file_panel(cx)))
            .on_action(cx.listener(|this, _: &SaveFile, _, cx| this.save_file(cx)))
            .on_action(cx.listener(|this, _: &ToggleReview, _, cx| this.toggle_review(cx)))
            .on_action(cx.listener(|this, _: &NextUnreviewed, _, cx| this.next_pending(cx)))
            .on_action(cx.listener(|this, _: &AddLineNote, window, cx| this.note_here(window, cx)))
            .on_action(cx.listener(|this, _: &ExtendNext, _, cx| this.extend_step(1, cx)))
            .on_action(cx.listener(|this, _: &ExtendPrevious, _, cx| this.extend_step(-1, cx)))
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(-1, cx)))
            .on_action(cx.listener(|this, _: &PageNext, _, cx| {
                let rows = this.page_rows();
                this.step(rows, cx);
            }))
            .on_action(cx.listener(|this, _: &PagePrevious, _, cx| {
                let rows = this.page_rows();
                this.step(-rows, cx);
            }))
            .on_action(cx.listener(|this, _: &SelectFirst, _, cx| this.travel(|_, _| 0, cx)))
            .on_action(
                cx.listener(|this, _: &SelectLast, _, cx| {
                    this.travel(|_, len| len as isize - 1, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &GoToWorkingCopy, _, cx| {
                let id = this.snapshot.working_copy.clone();
                this.app
                    .update(cx, |model, cx| model.jump_to_change(&id, cx));
            }))
            .on_action(cx.listener(|this, _: &GraphMode, window, cx| {
                this.set_mode(WorkbenchMode::Graph, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FocusMode, window, cx| {
                this.set_mode(WorkbenchMode::Focus, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| this.dismiss(window, cx)))
            .on_action(cx.listener(|this, _: &ScrubOlder, _, cx| {
                if !this.scrub_evolution(-1, false, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &ScrubNewer, _, cx| {
                if !this.scrub_evolution(1, false, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &WidenOlder, _, cx| {
                if !this.scrub_evolution(-1, true, cx) {
                    cx.propagate();
                }
            }))
            .on_action(cx.listener(|this, _: &WidenNewer, _, cx| {
                if !this.scrub_evolution(1, true, cx) {
                    cx.propagate();
                }
            }))
            .on_mouse_move(cx.listener(Self::drag_divider))
            .on_mouse_move(cx.listener(|this, event, _, cx| this.drag_tree_divider(event, cx)))
            .on_mouse_move(cx.listener(Self::drag_row_move))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    this.end_resize(cx);
                    this.end_tree_resize(cx);
                    this.drop_row(window, cx);
                }),
            )
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui::ModifiersChangedEvent, _, cx| {
                    this.drag_modifiers(event.modifiers, cx)
                },
            ))
            .children(self.render_drag_card(window, cx))
            .child(bounds_probe(self.bounds.clone()));
        if resizing {
            root = root.cursor(CursorStyle::ResizeLeftRight);
        } else if self.drag.active {
            root = root.cursor(CursorStyle::ClosedHand);
        }
        let (diff, files) = self.render_diff_pane(window, cx);
        if !collapsed {
            // A multi-file diff can arrive after the selection. Reveal the
            // row once at its actual viewport height, leaving subsequent
            // manual scrolling alone.
            let viewport = self.workbench_height - TOOLBAR_H - files.as_ref().map_or(0., |f| f.0);
            let selected = Self::range_edge(self.app.read(cx).ui());
            if self.graph_viewport != viewport || self.revealed.as_ref() != selected {
                self.graph_viewport = viewport;
                if let Some(id) = selected {
                    self.reveal(id);
                }
                self.revealed = selected.cloned();
            }
            let navigation = v_flex()
                .track_focus(&self.navigation_focus)
                .w(px(width))
                .flex_shrink_0()
                .h_full()
                .child(div().flex_1().min_h_0().child(self.graph.element(
                    gpui::StyleRefinement::default().size_full(),
                    window,
                    true,
                )))
                .children(files.map(|(_, panel)| panel));
            root =
                root.child(navigation).child({
                    let (min, max) = self.graph_limits();
                    let press = cx.listener(|this: &mut Self, _: &gpui::MouseDownEvent, _, cx| {
                        this.resizing = true;
                        cx.notify();
                    });
                    let click = cx.listener(Self::divider_click);
                    splitter(
                        "graph-divider",
                        "Resize graph panel",
                        &self.divider_focus,
                        gpui::Orientation::Vertical,
                        width,
                        min,
                        max,
                        resizing,
                        window,
                        cx,
                        |grip| grip.on_mouse_down(MouseButton::Left, press).on_click(click),
                    )
                    .on_action(cx.listener(|this, _: &Narrower, _, cx| this.nudge_graph(-STEP, cx)))
                    .on_action(cx.listener(|this, _: &Wider, _, cx| this.nudge_graph(STEP, cx)))
                    .on_action(cx.listener(|this, _: &Narrowest, _, cx| {
                        this.nudge_graph(f32::NEG_INFINITY, cx)
                    }))
                    .on_action(
                        cx.listener(|this, _: &Widest, _, cx| this.nudge_graph(f32::INFINITY, cx)),
                    )
                });
        }
        root.child(div().flex_1().min_w_0().h_full().child(diff))
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use gpui::{point, px, TestAppContext, WindowHandle};

    use crate::app::AppModel;
    use crate::diff::view::{DiffEvent, DiffTarget};
    use crate::logic::inspect::CompareMode;
    use crate::shell::Shell;

    /// The working copy's two-hunk file in the mock repo, and its second
    /// changed line: a target for every file, hunk and line action.
    const VIEWPORT: &str = "src/lib/components/diff/DiffViewport.svelte";
    /// A file the conflicted mock change `pmwzqkvt` leaves unresolved.
    const CONFLICTED: &str = "src/lib/components/conflicts/ConflictList.svelte";

    /// What may change the repository from a diff's menu.
    const CHANGING: [&str; 6] = [
        "diff.pick",
        "diff.moveFile",
        "diff.restoreFile",
        "diff.restoreHunk",
        "diff.restoreLine",
        "diff.resolve",
    ];

    fn on_line(path: &str, old: u32) -> DiffTarget {
        DiffTarget {
            path: Some(path.into()),
            old_no: Some(old),
            selection: Some("rows.slice".into()),
            ..DiffTarget::default()
        }
    }

    fn on_header(path: &str) -> DiffTarget {
        DiffTarget {
            path: Some(path.into()),
            on_header: true,
            ..DiffTarget::default()
        }
    }

    fn workbench(
        window: WindowHandle<Shell>,
        cx: &mut TestAppContext,
    ) -> gpui::Entity<super::WorkbenchView> {
        window
            .update(cx, |shell, _, _| shell.section::<super::WorkbenchView>())
            .unwrap()
            .expect("the workbench is on screen")
    }

    /// Right-click the diff surface over `target`, as its hit-testing
    /// reports it, and read back what the menu offers.
    fn menu_for(
        model: &gpui::Entity<AppModel>,
        window: WindowHandle<Shell>,
        target: DiffTarget,
        cx: &mut TestAppContext,
    ) -> Vec<&'static str> {
        model.update(cx, |model, cx| model.close_menu(cx));
        let surface = workbench(window, cx).read_with(cx, |view, _| view.surface.clone());
        surface.update(cx, |_, cx| {
            cx.emit(DiffEvent::Context {
                position: point(px(900.), px(300.)),
                target,
            })
        });
        model.read_with(cx, |model, _| {
            model
                .menu
                .iter()
                .flat_map(|menu| menu.sections.iter().flatten())
                .map(|item| item.id)
                .collect()
        })
    }

    fn changing(ids: &[&'static str]) -> Vec<&'static str> {
        ids.iter()
            .copied()
            .filter(|id| CHANGING.contains(id))
            .collect()
    }

    /// The mock repo planted in a window, settled with the working copy's
    /// diff on screen.
    fn mock_workbench(
        name: &str,
        cx: &mut TestAppContext,
    ) -> (
        crate::testing::Scratch,
        gpui::Entity<AppModel>,
        WindowHandle<Shell>,
    ) {
        let dir = crate::testing::scratch(name);
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        (dir, model, window)
    }

    #[gpui::test]
    fn a_remapped_graph_action_replaces_the_key_and_the_hint(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("shortcut-remap", cx);
        let view = workbench(window, cx);
        let keys = window.into();
        let graph = view.read_with(cx, |view, _| view.graph_focus.clone());
        let describe = *crate::shortcuts::EDITABLE
            .iter()
            .find(|item| item.0 == "change.describe")
            .unwrap();
        model.update(cx, |m, cx| {
            crate::shortcuts::current(cx)
                .assign(describe, "u")
                .unwrap()
                .save(&mut m.store, cx);
            assert_eq!(crate::shortcuts::display(cx, "D"), "U");
        });
        window
            .update(cx, |_, window, cx| window.focus(&graph, cx))
            .unwrap();
        crate::testing::press(keys, "d", cx);
        assert_eq!(
            view.read_with(cx, |view, _| view.header.tray.clone()),
            super::header::Tray::None
        );
        crate::testing::press(keys, "u", cx);
        assert_eq!(
            view.read_with(cx, |view, _| view.header.tray.clone()),
            super::header::Tray::Edit
        );
    }

    #[gpui::test]
    fn saving_a_view_preserves_other_windows_edits_and_checks_name_collisions(
        cx: &mut TestAppContext,
    ) {
        use crate::store::SavedView;

        let (_dir, model, window) = mock_workbench("shared-views", cx);
        let view = workbench(window, cx);
        let (mut other, path) =
            model.read_with(cx, |m, _| (m.store.new_window(), m.repo_path().unwrap()));
        let saved = |name: &str, revset: &str| SavedView {
            name: name.into(),
            revset: revset.into(),
        };
        let mine = saved("mine", "mine()");
        let all = saved("all", "all()");
        let save = |cx: &mut TestAppContext| {
            view.update(cx, |v, cx| {
                v.view_menu
                    .name
                    .update(cx, |field, cx| field.set_text("mine", cx));
                v.view_menu
                    .revset
                    .update(cx, |field, cx| field.set_text("mine()", cx));
                v.commit_save_view(cx);
            })
        };
        other.set_saved_views(&path, std::slice::from_ref(&all));
        save(cx);
        assert_eq!(other.saved_views(&path), [all, mine.clone()]);

        // The other window deletes one view and replaces the one being edited.
        let changed = saved("mine", "@");
        other.set_saved_views(&path, std::slice::from_ref(&changed));
        save(cx);
        assert_eq!(other.saved_views(&path), [changed]);
        view.read_with(cx, |v, cx| {
            assert!(v.view_menu.error.is_some());
            assert_eq!(v.view_menu.name.read(cx).text(), "mine");
        });
        save(cx);
        assert_eq!(other.saved_views(&path), [mine]);
    }

    #[gpui::test]
    fn revset_completion_keeps_the_caret_and_undo_history(cx: &mut TestAppContext) {
        let (_dir, _, window) = mock_workbench("revset-completion", cx);
        let view = workbench(window, cx);
        let keys = window.into();
        window
            .update(cx, |_, w, cx| {
                view.update(cx, |v, cx| v.toggle_view_menu(w, cx))
            })
            .unwrap();
        cx.run_until_parked();
        let field = view.read_with(cx, |v, _| v.view_menu.revset.clone());
        let read = |cx: &mut TestAppContext| field.read_with(cx, |f, _| f.text().to_owned());
        cx.simulate_input(keys, "@ | anc");
        crate::testing::press(keys, "tab", cx);
        assert_eq!(read(cx), "@ | ancestors()");
        crate::testing::press(keys, "cmd-z", cx);
        assert_eq!(read(cx), "@ | anc");
        crate::testing::press(keys, "tab", cx);
        cx.simulate_input(keys, "mi");
        crate::testing::press(keys, "tab", cx);
        assert_eq!(read(cx), "@ | ancestors(mine())");
        crate::testing::press(keys, "cmd-a", cx);
        cx.simulate_input(keys, "co");
        crate::testing::press(keys, "down tab", cx);
        assert_eq!(read(cx), "commit_id()");
        crate::testing::press(keys, "escape", cx);
        assert!(!view.read_with(cx, |v, _| v.view_menu.popover.is_open()));
    }

    #[gpui::test]
    fn zoom_tracks_both_diffs_and_resets(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("zoom", cx);
        let view = workbench(window, cx);
        let graph = view.read_with(cx, |v, _| v.graph_focus.clone());
        window
            .update(cx, |_, window, cx| window.focus(&graph, cx))
            .unwrap();
        for (key, size) in [("cmd-=", 13), ("cmd-+", 14), ("cmd--", 13), ("cmd-0", 12)] {
            crate::testing::press(window.into(), key, cx);
            view.read_with(cx, |v, cx| {
                assert_eq!(v.surface.read(cx).font_size, size);
                assert_eq!(v.evolution.surface.read(cx).font_size, size);
                assert_eq!(
                    model.read(cx).store.pref::<u8>("diff.font_size"),
                    Some(size)
                );
            });
        }
    }

    #[gpui::test]
    fn absorb_does_nothing_until_confirmed(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("absorb", cx);
        let view = workbench(window, cx);
        let open = |cx: &mut TestAppContext| {
            model.update(cx, |m, cx| m.send_intent(crate::app::UiIntent::Absorb, cx));
            cx.run_until_parked();
            assert!(view.read_with(cx, |v, _| v.absorb_preview().is_some()));
        };
        open(cx);
        crate::testing::press(window.into(), "escape", cx);
        assert!(model.read_with(cx, |m, _| m.ui().last_mutation.is_none()));
        open(cx);
        crate::testing::press(window.into(), "cmd-enter", cx);
        model.read_with(cx, |m, _| {
            assert!(m
                .ui()
                .last_mutation
                .as_ref()
                .unwrap()
                .outcome
                .summary
                .starts_with("Absorbed"));
        });
    }

    #[gpui::test]
    fn drag_handles_distinguish_refs_edits_and_range_plans(cx: &mut TestAppContext) {
        use super::header::Tray;
        use gpui::{Modifiers, MouseButton::Left, VisualTestContext};
        let dir = crate::testing::scratch("drag-handles");
        let model = crate::testing::install(&dir, cx);
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.try_demo(cx));
        cx.run_until_parked();
        let view = workbench(window, cx);
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        let cx = &mut visual;
        cx.simulate_resize(gpui::size(px(1280.), px(830.)));
        cx.run_until_parked();
        let snapshot =
            |cx: &VisualTestContext| model.read_with(cx, |m, _| m.snapshot().cloned().unwrap());
        let original = snapshot(cx);
        let wc = original.working_copy.clone();
        let parent = crate::logic::inspect::find_node(&original, &wc)
            .unwrap()
            .parents[0]
            .clone();
        let weekend = original
            .bookmarks
            .iter()
            .find(|b| b.name == "weekend")
            .unwrap()
            .target
            .clone();
        let drag = |cx: &mut VisualTestContext, handle: &'static str, target: &str| {
            let row = |id: &str| {
                view.read_with(cx, |v, _| {
                    v.drag
                        .rows
                        .borrow()
                        .iter()
                        .find(|(k, _)| k == id)
                        .unwrap()
                        .1
                        .center()
                })
            };
            let to = row(target);
            let from = if handle == "selected" {
                row(&wc)
            } else {
                cx.debug_bounds(handle)
                    .unwrap_or_else(|| panic!("missing handle {handle}"))
                    .center()
            };
            let none = Modifiers::none();
            cx.simulate_mouse_move(from, None, none);
            cx.simulate_mouse_down(from, Left, none);
            cx.simulate_mouse_move(to, Left, none);
            cx.simulate_mouse_up(to, Left, none);
            cx.run_until_parked();
        };
        drag(cx, "drag-bookmark-departures", &weekend);
        let moved = snapshot(cx);
        assert_eq!(
            moved
                .bookmarks
                .iter()
                .find(|b| b.name == "departures")
                .unwrap()
                .target,
            weekend
        );
        assert_eq!(moved.working_copy, wc);
        model.update(cx, |m, cx| m.undo_last_mutation(cx));
        cx.run_until_parked();
        drag(cx, "drag-working-copy", &weekend);
        assert_eq!(snapshot(cx).working_copy, weekend);
        model.update(cx, |m, cx| m.undo_last_mutation(cx));
        cx.run_until_parked();
        model.update(cx, |m, cx| m.select_node(Some(wc.clone()), cx));
        cx.run_until_parked();
        let before = snapshot(cx).operations[0].id.clone();
        drag(cx, "tree-last", &weekend);
        view.read_with(cx, |v, cx| {
            assert_eq!(v.header.tray, Tray::Split);
            assert_eq!(v.current_dest(cx), Some(weekend.clone()));
            assert_eq!(v.header.split.len(), 1);
            assert!(v.header.split.contains_key("schedule.js"));
        });
        view.update(cx, |v, cx| {
            v.pick_part(1, crate::logic::split::Part::File, cx);
            v.pick_part(0, crate::logic::split::Part::Hunk(0), cx);
        });
        cx.run_until_parked();
        let picks = view.read_with(cx, |v, _| v.header.split.clone());
        drag(cx, "drag-checked", &parent);
        view.read_with(cx, |v, cx| {
            assert_eq!(v.current_dest(cx), Some(parent.clone()));
            assert_eq!(v.header.split, picks);
        });
        cx.simulate_keystrokes("escape");
        model.update(cx, |m, cx| m.extend_selection(parent.clone(), cx));
        cx.run_until_parked();
        drag(cx, "selected", &weekend);
        view.read_with(cx, |v, _| {
            assert_eq!(v.header.tray, Tray::Rebase);
            assert_eq!(v.header.parents, [weekend]);
        });
        assert_eq!(snapshot(cx).operations[0].id, before);
    }

    #[gpui::test]
    fn shift_drop_waits_for_the_source_diff_and_confirmation(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton::Left, VisualTestContext};
        let (_dir, model, window) = mock_workbench("drop-squash", cx);
        let view = workbench(window, cx);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let row = |id: &str| view.read_with(&cx, |v, _| {
            v.drag.rows.borrow().iter().find(|(key, _)| key == id).unwrap().1.center()
        });
        let (from, to) = (row("lwnouzpy"), row("swkmlnxu"));
        let shift = Modifiers {
            shift: true,
            ..Modifiers::none()
        };
        cx.simulate_mouse_move(from, None, shift);
        cx.simulate_mouse_down(from, Left, shift);
        cx.simulate_mouse_move(to, Left, shift);
        cx.simulate_mouse_up(to, Left, shift);
        cx.run_until_parked();
        view.read_with(&cx, |v, cx| {
            assert_eq!(v.revealed.as_deref(), Some("lwnouzpy"));
            assert_eq!(v.current_dest(cx).as_deref(), Some("swkmlnxu"));
            assert!(!v.split_picks().unwrap().is_empty());
        });
        assert!(model.read_with(&cx, |m, _| m.ui().last_mutation.is_none()));
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        assert!(model.read_with(&cx, |m, _| m.ui().last_mutation.is_some()));
    }

    #[gpui::test]
    fn range_rebase_defaults_to_the_selection_and_excludes_it_from_destinations(
        cx: &mut TestAppContext,
    ) {
        let (_dir, model, window) = mock_workbench("range-rebase", cx);
        let view = workbench(window, cx);
        model.update(cx, |m, cx| {
            m.select_node(Some("lwnouzpy".into()), cx);
            m.extend_selection("mvkortsq".into(), cx);
        });
        cx.run_until_parked();
        let graph = view.read_with(cx, |v, _| v.graph_focus.clone());
        window
            .update(cx, |_, window, cx| window.focus(&graph, cx))
            .unwrap();
        crate::testing::press(window.into(), "r", cx);
        let moving = view.read_with(cx, |v, _| v.rewrite_preview().unwrap().0);
        assert_eq!(
            moving,
            ["lwnouzpy".to_owned(), "mvkortsq".to_owned()]
                .into_iter()
                .collect()
        );
        view.update(cx, |v, cx| {
            v.header.dest = Some("lwnouzpy".into());
            v.drop_gone_picks();
            assert!(v.header.dest.is_none());
            v.header.dest = Some("swkmlnxu".into());
            cx.notify();
        });
        crate::testing::press(window.into(), "cmd-enter", cx);
        model.read_with(cx, |m, _| {
            let parents = |id: &str| {
                &m.snapshot()
                    .unwrap()
                    .nodes
                    .iter()
                    .find(|n| n.id == id)
                    .unwrap()
                    .parents
            };
            assert_eq!(parents("lwnouzpy"), &["mvkortsq"]);
            assert_eq!(parents("mvkortsq"), &["swkmlnxu"]);
            assert_eq!(parents("ktpqsmxw"), &["nzpwlxvr"]);
        });
    }

    #[gpui::test]
    fn range_actions_confirm_and_undo_as_one_operation(cx: &mut TestAppContext) {
        use super::header::{Confirm, Tray};
        for (key, confirm, left) in [("a", Confirm::Abandon, 0), ("s", Confirm::Squash, 1)] {
            let (_dir, model, window) = mock_workbench("range-rewrite", cx);
            let view = workbench(window, cx);
            let keys = window.into();
            model.update(cx, |m, cx| m.extend_selection("mvkortsq".into(), cx));
            cx.run_until_parked();
            let range = model.read_with(cx, |m, _| m.ui().selected_range.clone().unwrap());
            assert_eq!(range.len(), 3);
            let graph = view.read_with(cx, |v, _| v.graph_focus.clone());
            window
                .update(cx, |_, window, cx| window.focus(&graph, cx))
                .unwrap();
            crate::testing::press(keys, key, cx);
            assert_eq!(
                view.read_with(cx, |v, _| v.header.tray.clone()),
                Tray::Confirm(confirm)
            );
            let moving = view.read_with(cx, |v, _| v.rewrite_preview().unwrap().0);
            assert_eq!(moving, range.iter().cloned().collect());
            assert!(model.read_with(cx, |m, _| m.ui().last_mutation.is_none()));
            crate::testing::press(keys, "cmd-enter", cx);
            let count = |cx: &TestAppContext| {
                model.read_with(cx, |m, _| {
                    m.snapshot()
                        .unwrap()
                        .nodes
                        .iter()
                        .filter(|n| range.contains(&n.id))
                        .count()
                })
            };
            assert_eq!(count(cx), left);
            model.update(cx, |m, cx| m.undo_last_mutation(cx));
            cx.run_until_parked();
            assert_eq!(count(cx), 3);
        }
    }

    /// `lwnouzpy`'s evolution open on its middle rewrite (`9e12ff30` →
    /// `b7f2c9d1`), whose diff is not the change's own: the step reworked
    /// `VirtualDiffList.svelte` and added `virtual.test.ts`.
    fn evolution_step(
        model: &gpui::Entity<AppModel>,
        window: WindowHandle<Shell>,
        cx: &mut TestAppContext,
    ) -> gpui::Entity<crate::diff::view::DiffSurface> {
        model.update(cx, |model, cx| {
            model.select_node(Some("lwnouzpy".into()), cx);
            model.open_evolution("lwnouzpy".into(), cx);
        });
        cx.run_until_parked();
        let view = workbench(window, cx);
        view.update(cx, |view, cx| assert!(view.scrub_evolution(-1, false, cx)));
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            let surface = view.evolution.surface.clone();
            let paths: Vec<String> = surface
                .read(cx)
                .files()
                .iter()
                .map(|file| file.path.to_string())
                .collect();
            assert!(
                paths.iter().any(|path| path.ends_with("virtual.test.ts")),
                "{paths:?}"
            );
            surface
        })
    }

    /// Choose an Edit menu item the way the menu bar does: it is offered
    /// when the focused view answers it, and choosing it dispatches it
    /// there. False when the item would be greyed out.
    fn choose(action: &dyn gpui::Action, cx: &mut TestAppContext) -> bool {
        cx.update(|cx| {
            let offered = cx.is_action_available(action);
            if offered {
                cx.dispatch_action(action);
            }
            offered
        })
    }

    /// Give `surface` the keys in the key window, the one the menu bar
    /// acts on.
    fn focus(
        window: WindowHandle<Shell>,
        surface: &gpui::Entity<crate::diff::view::DiffSurface>,
        cx: &mut TestAppContext,
    ) {
        window
            .update(cx, |_, window, cx| {
                window.activate_window();
                window.focus(&gpui::Focusable::focus_handle(surface.read(cx), cx), cx)
            })
            .unwrap();
        cx.run_until_parked();
    }

    /// Edit ▸ Select All, then Edit ▸ Copy, on a focused diff that shows
    /// `line`.
    fn select_all_and_copy(
        window: WindowHandle<Shell>,
        surface: &gpui::Entity<crate::diff::view::DiffSurface>,
        line: &str,
        cx: &mut TestAppContext,
    ) {
        use crate::ui::input::{Copy, SelectAll};
        focus(window, surface, cx);
        // Nothing is selected yet: Copy is greyed out.
        assert!(!choose(&Copy, cx));
        assert!(choose(&SelectAll, cx));
        let all = surface
            .read_with(cx, |surface, _| surface.selected_text())
            .expect("Select All selects the diff");
        assert!(all.contains(line), "{all}");
        assert!(choose(&Copy, cx));
        let copied = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(copied.as_deref(), Some(all.as_str()));
    }

    /// The menu on screen, item for item: what each says and does, what it
    /// acts on, and whether it is on offer.
    fn sections(
        model: &gpui::Entity<AppModel>,
        cx: &mut TestAppContext,
    ) -> Vec<crate::logic::menu::MenuSection> {
        model.read_with(cx, |model, _| {
            model
                .menu
                .as_ref()
                .map(|menu| menu.sections.clone())
                .unwrap_or_default()
        })
    }

    /// Right-click a file's row in the tree, and read back the menu.
    fn tree_menu(
        model: &gpui::Entity<AppModel>,
        window: WindowHandle<Shell>,
        path: &str,
        cx: &mut TestAppContext,
    ) -> Vec<crate::logic::menu::MenuSection> {
        model.update(cx, |model, cx| model.close_menu(cx));
        let view = workbench(window, cx);
        let index = view
            .read_with(cx, |view, cx| {
                let files = view.surface.read(cx).files();
                files.iter().position(|file| file.path.as_ref() == path)
            })
            .unwrap_or_else(|| panic!("{path} is in the tree"));
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| {
                    view.open_tree_menu(index, point(px(120.), px(300.)), window, cx)
                })
            })
            .unwrap();
        sections(model, cx)
    }

    #[gpui::test]
    fn a_file_in_the_tree_offers_what_its_diff_header_offers(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("tree-menu", cx);
        let working = model.read_with(cx, |model, _| {
            model.snapshot().unwrap().working_copy.clone()
        });
        for (change, path) in [
            // Modified, in the working copy.
            (working.as_str(), VIEWPORT),
            // Removed.
            ("mvkortsq", "src/lib/components/diff/rowHeightCache.ts"),
            // Conflicted.
            ("pmwzqkvt", CONFLICTED),
            // In an immutable change.
            ("uvkmrtpz", "CHANGELOG.md"),
        ] {
            model.update(cx, |model, cx| model.select_node(Some(change.into()), cx));
            cx.run_until_parked();
            menu_for(&model, window, on_header(path), cx);
            let header = sections(&model, cx);
            let tree = tree_menu(&model, window, path, cx);
            assert!(
                tree.iter().flatten().any(|item| item.id == "diff.copyPath"),
                "{path}"
            );
            assert_eq!(tree, header, "{path}");
        }

        // While another change's diff loads (one not read before), the
        // tree's rows are the old diff's, and offer what its dimmed header
        // does: nothing to change.
        model.update(cx, |model, cx| {
            model.select_node(Some("toznkvpq".into()), cx)
        });
        let loading = tree_menu(&model, window, "CHANGELOG.md", cx);
        assert!(
            loading
                .iter()
                .flatten()
                .all(|item| !item.id.starts_with("diff.")),
            "{loading:?}"
        );
        menu_for(&model, window, on_header("CHANGELOG.md"), cx);
        assert_eq!(loading, sections(&model, cx));
        cx.run_until_parked();
    }

    /// Whether the tree row for `key` lies wholly inside the tree's
    /// viewport on the last frame.
    fn tree_row_in_view(
        view: &gpui::Entity<super::WorkbenchView>,
        key: &str,
        cx: &mut TestAppContext,
    ) -> bool {
        view.read_with(cx, |view, _| {
            let rows = crate::logic::tree::visible_tree_rows(
                &view.diff.tree_rows,
                &view.diff.tree_collapsed,
            );
            let index = rows
                .iter()
                .position(|row| row.path() == key)
                .unwrap_or_else(|| panic!("{key} is a visible row"));
            let state = view.diff.tree_scroll.0.borrow();
            let scroll = &state.base_handle;
            let height = px(super::diffpane::TREE_ROW_H);
            let top = height * index + scroll.offset().y;
            top >= px(0.)
                && top + height
                    <= scroll.bounds().size.height - px(super::diffpane::TREE_PADDING * 2.)
        })
    }

    #[gpui::test]
    fn the_tree_keeps_the_file_being_read_and_the_keyboard_in_view(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("tree-in-view");
        let model = crate::testing::install(&dir, cx);
        let repo = crate::testing::jj_repo(&dir, "wide");
        // Sixty new files in two folders: a tree taller than its pane.
        for folder in ["alpha", "omega"] {
            std::fs::create_dir_all(Path::new(&repo).join(folder)).unwrap();
            for n in 0..30 {
                let file = Path::new(&repo)
                    .join(folder)
                    .join(format!("file{n:02}.txt"));
                std::fs::write(file, "a line\n").unwrap();
            }
        }
        let window = cx.add_window(Shell::new);
        model.update(cx, |model, cx| model.open_repo_at(repo.clone(), cx));
        cx.run_until_parked();
        let view = workbench(window, cx);
        let surface = view.read_with(cx, |view, _| view.surface.clone());
        let last_bounds = |cx: &mut TestAppContext| {
            gpui::VisualTestContext::from_window(window.into(), cx).debug_bounds("tree-last")
        };
        assert!(
            last_bounds(cx).is_none(),
            "offscreen rows should not be built"
        );
        assert!(!tree_row_in_view(&view, "omega/file29.txt", cx));

        // The file being read: the diff scrolled to its end.
        let read = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, cx| {
                let path = view.surface.read(cx).files()[view.diff.active_file]
                    .path
                    .clone();
                let rows = &view.diff.tree_rows;
                crate::logic::tree::active_row_key(rows, &view.diff.tree_collapsed, &path)
                    .to_owned()
            })
        };
        let to_end = |cx: &mut TestAppContext| {
            surface.update(cx, |surface, cx| surface.scroll_to(0., cx));
            cx.run_until_parked();
            surface.update(cx, |surface, cx| surface.scroll_to(f32::MAX, cx));
            cx.run_until_parked();
        };
        let keys = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    let focus = view.read(cx).diff.tree_focus.clone();
                    window.focus(&focus, cx);
                })
                .unwrap();
            cx.simulate_keystrokes(window.into(), "end");
            let last = view.read_with(cx, |view, _| view.diff.tree_cursor.clone().unwrap());
            assert!(tree_row_in_view(&view, &last, cx), "{last} after End");
            assert!(last_bounds(cx).is_some(), "End must mount the final row");
            cx.simulate_keystrokes(window.into(), "home");
            assert!(tree_row_in_view(&view, "alpha", cx), "alpha after Home");
        };

        to_end(cx);
        let reading = read(cx);
        assert!(reading.starts_with("omega/"), "{reading}");
        assert!(tree_row_in_view(&view, &reading, cx), "{reading}");
        keys(cx);

        // Folded, the directory stands in for the file being read, and is
        // the row brought into view.
        view.update(cx, |view, cx| {
            view.diff.tree_collapsed.insert("omega".into());
            cx.notify();
        });
        to_end(cx);
        assert_eq!(read(cx), "omega");
        assert!(tree_row_in_view(&view, "omega", cx));
        keys(cx);
    }

    #[gpui::test]
    fn an_overview_file_jump_belongs_to_the_opened_tab_even_across_pages(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("overview-file");
        let model = crate::testing::install(&dir, cx);
        let repo = crate::testing::jj_repo(&dir, "wide");
        for i in 0..175 {
            std::fs::write(
                Path::new(&repo).join(format!("f{i:03}.txt")),
                format!("text {i}\n").repeat(26),
            )
            .unwrap();
        }
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.open_repo_at(repo.clone(), cx));
        cx.run_until_parked();
        let id = model.read_with(cx, |m, _| m.snapshot().unwrap().working_copy.clone());
        for index in [8, 165] {
            model.update(cx, |m, cx| m.try_demo(cx));
            cx.run_until_parked();
            model.update(cx, |m, cx| m.show_overview(cx));
            cx.run_until_parked();
            let outgoing = workbench(window, cx);
            model.update(cx, |m, cx| {
                m.close_overlay(cx);
                m.open_target(
                    &repo,
                    id.clone(),
                    Some(crate::app::UiIntent::File(format!("f{index:03}.txt"))),
                    cx,
                )
            });
            cx.run_until_parked();
            outgoing.read_with(cx, |v, _| assert_ne!(v.snapshot.repo_path, repo));
            let view = workbench(window, cx);
            view.read_with(cx, |v, _| assert_eq!(v.diff.active_file, index));
        }
    }

    #[gpui::test]
    fn file_jumps_page_in_pictures_after_the_image_budget(cx: &mut TestAppContext) {
        use jiji_core::snapshot::FileDiffContent;
        let dir = crate::testing::scratch("paged-images");
        let model = crate::testing::install(&dir, cx);
        let repo = crate::testing::jj_repo(&dir, "images");
        let path = Path::new(&repo);
        std::fs::write(
            path.join(".jj/repo/config.toml"),
            "snapshot.max-new-file-size = \"8MiB\"\n",
        )
        .unwrap();
        for (i, name) in ["a.png", "b.png", "c.png"].iter().enumerate() {
            let mut bytes = include_bytes!("../../diff/fixtures/clear.png").to_vec();
            bytes.resize(6 << 20, i as u8);
            std::fs::write(path.join(name), bytes).unwrap();
        }
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        cx.run_until_parked();
        let view = workbench(window, cx);
        let visible = |cx: &mut TestAppContext| {
            view.read_with(cx, |v, _| {
                let diff = v.diff.current().unwrap();
                assert_eq!(diff.files.len(), 3);
                diff.files
                    .iter()
                    .filter_map(|file| match &file.content {
                        FileDiffContent::Image {
                            new: Some(image), ..
                        } if image.data.is_some() => Some(file.path.clone()),
                        FileDiffContent::Omitted => None,
                        _ => panic!("incomplete image on the active page"),
                    })
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(visible(cx), ["a.png", "b.png"]);
        view.update(cx, |v, cx| v.jump_to_file(2, cx));
        cx.run_until_parked();
        assert_eq!(visible(cx), ["c.png"]);
        view.update(cx, |v, cx| v.jump_to_file(0, cx));
        cx.run_until_parked();
        assert_eq!(visible(cx), ["a.png", "b.png"]);
    }

    #[gpui::test]
    fn jumping_across_pages_keeps_the_path_index_and_whole_change_counts(cx: &mut TestAppContext) {
        use jiji_core::snapshot::FileDiffContent;
        let dir = crate::testing::scratch("paged-diff");
        let model = crate::testing::install(&dir, cx);
        let repo = crate::testing::jj_repo(&dir, "wide");
        for i in 0..270 {
            std::fs::write(
                Path::new(&repo).join(format!("f{i:03}.txt")),
                format!("text {i}\n").repeat(25),
            )
            .unwrap();
        }
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        cx.run_until_parked();
        let view = workbench(window, cx);
        let loaded = |i: usize, cx: &mut TestAppContext| {
            view.read_with(cx, |v, _| {
                let diff = v.diff.current().unwrap();
                assert_eq!(diff.files.len(), 270);
                matches!(diff.files[i].content, FileDiffContent::Text { .. })
            })
        };
        assert!(loaded(0, cx));
        assert!(!loaded(269, cx));
        view.read_with(cx, |v, _| {
            assert_eq!(v.diff.totals_status(), Some("Counting…"))
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(60));
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            assert!(v.diff.totals.complete && v.diff.totals.known == (6750, 0))
        });
        // Two clicks before either worker returns. The later one wins.
        view.update(cx, |v, cx| {
            v.jump_to_file(150, cx);
            v.jump_to_file(269, cx);
        });
        cx.run_until_parked();
        assert!(loaded(269, cx));
        assert!(!loaded(0, cx));
        view.read_with(cx, |v, _| {
            assert_eq!(v.diff.active_file, 269);
            assert!(v.diff.totals.complete && v.diff.totals.known == (6750, 0));
        });
        view.update(cx, |v, cx| v.jump_to_file(0, cx));
        cx.run_until_parked();
        assert!(loaded(0, cx));
        assert!(!loaded(269, cx));

        // The jump list uses one focus stop and creates only visible rows.
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let button = visual.debug_bounds("files-button").unwrap();
        visual.simulate_click(button.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        assert!(visual.debug_bounds("jump-file-0").is_some());
        assert!(visual.debug_bounds("jump-file-269").is_none());
        visual.simulate_keystrokes("end");
        visual.run_until_parked();
        assert!(visual.debug_bounds("jump-file-269").is_some());
        visual.simulate_keystrokes("enter");
        visual.run_until_parked();
        assert!(visual.debug_bounds("files-menu").is_none());
        view.read_with(&visual, |v, _| assert_eq!(v.diff.active_file, 269));
    }

    #[gpui::test]
    fn find_indexes_unloaded_hunks_and_cancels_the_previous_query(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("search-pages");
        let model = crate::testing::install(&dir, cx);
        let repo = crate::testing::jj_repo(&dir, "search");
        for i in 0..300 {
            let text = match i {
                0 => "old query",
                180 => "héllo SEARCH_THIS",
                299 => "search_this search_THIS",
                _ => "no hits here",
            };
            std::fs::write(Path::new(&repo).join(format!("f{i:03}.rs")), text).unwrap();
        }
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        cx.run_until_parked();
        let view = workbench(window, cx);
        let surface = view.read_with(cx, |v, _| v.surface.clone());
        surface.update(cx, |s, cx| {
            s.set_find("old query", cx);
            assert_eq!(s.set_find("search_this", cx), 0);
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_millis(90));
        cx.run_until_parked();
        for (pos, file) in [(0, 180), (1, 299), (2, 299), (0, 180)] {
            surface.read_with(cx, |s, _| assert_eq!(s.find_position(), (pos, 3)));
            view.read_with(cx, |v, _| assert_eq!(v.diff.active_file, file));
            surface.update(cx, |s, cx| s.find_step(1, cx));
            cx.run_until_parked();
        }
        surface.update(cx, |s, cx| s.clear_find(cx));
        surface.read_with(cx, |s, _| assert_eq!(s.find_position(), (0, 0)));
    }

    #[gpui::test]
    fn a_diff_seen_before_is_back_on_screen_in_the_same_frame(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("warm-diff", cx);
        let paths = |cx: &mut TestAppContext| {
            workbench(window, cx).read_with(cx, |view, cx| {
                let files = view.surface.read(cx).files();
                files
                    .iter()
                    .map(|file| file.path.to_string())
                    .collect::<Vec<_>>()
            })
        };
        model.update(cx, |model, cx| {
            model.select_node(Some("mvkortsq".into()), cx)
        });
        cx.run_until_parked();
        let measured = paths(cx);
        model.update(cx, |model, cx| {
            model.select_node(Some("pmwzqkvt".into()), cx)
        });
        cx.run_until_parked();
        assert_ne!(paths(cx), measured);

        // Nothing runs between the click and the next frame: the cached
        // diff is on the surface already, fresh, and nothing dims.
        model.update(cx, |model, cx| {
            model.select_node(Some("mvkortsq".into()), cx)
        });
        assert_eq!(paths(cx), measured);
        workbench(window, cx).read_with(cx, |view, _| assert!(view.diff.fresh()));
    }

    /// Right-click the evolution's diff over `target`, and read back the
    /// menu.
    fn evolution_menu(
        model: &gpui::Entity<AppModel>,
        surface: &gpui::Entity<crate::diff::view::DiffSurface>,
        target: DiffTarget,
        cx: &mut TestAppContext,
    ) -> Vec<crate::logic::menu::MenuSection> {
        model.update(cx, |model, cx| model.close_menu(cx));
        surface.update(cx, |_, cx| {
            cx.emit(DiffEvent::Context {
                position: point(px(900.), px(300.)),
                target,
            })
        });
        sections(model, cx)
    }

    /// Choose a menu item by its id, as a click on it would, and read the
    /// clipboard it filled.
    fn copied(
        model: &gpui::Entity<AppModel>,
        menu: &[crate::logic::menu::MenuSection],
        id: &str,
        cx: &mut TestAppContext,
    ) -> String {
        let item = menu
            .iter()
            .flatten()
            .find(|item| item.id == id)
            .unwrap_or_else(|| panic!("{id} is on offer"));
        let action = item.action.clone().expect("a copy acts");
        model.update(cx, |model, cx| model.run_action(action, cx));
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .expect("copied text")
    }

    #[gpui::test]
    fn the_evolution_diff_offers_its_version_to_read_and_nothing_to_change(
        cx: &mut TestAppContext,
    ) {
        const LIST: &str = "src/lib/components/diff/VirtualDiffList.svelte";
        let (_dir, model, window) = mock_workbench("evolution-menu", cx);
        let surface = evolution_step(&model, window, cx);
        // The step's first added line, in the file it reworked.
        let on_added = DiffTarget {
            path: Some(LIST.into()),
            new_no: Some(3),
            ..DiffTarget::default()
        };
        let menu = evolution_menu(&model, &surface, on_added.clone(), cx);
        let ids: Vec<&str> = menu.iter().flatten().map(|item| item.id).collect();
        assert!(changing(&ids).is_empty(), "{ids:?}");

        let step = "--- a/src/lib/components/diff/VirtualDiffList.svelte\n\
                    +++ b/src/lib/components/diff/VirtualDiffList.svelte\n\
                    @@ -2,2 +2,3 @@\n   let { files, viewport } = $props();\n\
                    -  const rows = $derived(files.flatMap(fileRows));\n\
                    +  const rows = $derived(files.flatMap(fileRows).slice(range.first, range.last + 1));\n\
                    +  const range = $derived(visibleRange(viewport, rows.length));\n";
        assert_eq!(copied(&model, &menu, "diff.copyHunk", cx), step);
        // The file as that version changed it, not as the change adds it
        // today (whole, from /dev/null).
        assert_eq!(copied(&model, &menu, "diff.copyFilePatch", cx), step);
        assert_eq!(copied(&model, &menu, "diff.copyPath", cx), LIST);

        // Widened, the span's diff has yet to arrive: the surface still
        // holds the step's, and names no file until it does.
        let view = workbench(window, cx);
        view.update(cx, |view, cx| assert!(view.scrub_evolution(-1, true, cx)));
        let loading = evolution_menu(&model, &surface, on_added.clone(), cx);
        assert!(
            loading
                .iter()
                .flatten()
                .all(|item| !item.id.starts_with("diff.")),
            "{loading:?}"
        );
        cx.run_until_parked();
        let widened = evolution_menu(&model, &surface, on_added, cx);
        assert!(widened
            .iter()
            .flatten()
            .any(|item| item.id == "diff.copyFilePatch"));
    }

    #[gpui::test]
    fn annotate_reaches_its_last_column_by_a_dragged_thumb(cx: &mut TestAppContext) {
        use gpui::{size, Modifiers, MouseButton, VisualTestContext};
        let dir = crate::testing::scratch("annotate-pan");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        let working = snapshot.working_copy.clone();
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        // A pane narrow enough that the file's lines outrun its code column.
        let window = cx.open_window(size(px(900.), px(700.)), Shell::new);
        model.update(cx, |model, cx| {
            model.open_annotate(working, VIEWPORT.into(), cx)
        });
        cx.run_until_parked();
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let track = cx
            .debug_bounds("annotate-pan")
            .expect("the thumb is there when the lines outrun the pane");

        // Grab the thumb at rest, at the track's left end, and drag it past
        // the right end, the way a mouse would.
        let at = point(track.left() + px(6.), track.center().y);
        let none = Modifiers::none();
        cx.simulate_mouse_move(at, None, none);
        cx.simulate_mouse_down(at, MouseButton::Left, none);
        cx.simulate_mouse_move(
            point(track.right() + px(60.), at.y),
            MouseButton::Left,
            none,
        );
        cx.simulate_mouse_up(
            point(track.right() + px(60.), at.y),
            MouseButton::Left,
            none,
        );
        let (pan, max) = workbench(window, &mut cx)
            .read_with(&cx, |view, _| (view.annotate.pan, view.annotate.max_pan));
        assert!(max > 0. && pan == max, "panned {pan} of {max}");

        // The origins do not pan: the first line's still takes the graph to
        // the change it came from.
        let lines = cx.debug_bounds("annotate-lines").unwrap();
        cx.simulate_click(point(lines.left() + px(40.), lines.top() + px(9.)), none);
        model.read_with(&cx, |model, _| {
            assert_eq!(model.ui().selected_node.as_deref(), Some("nzpwlxvr"));
        });
    }

    #[gpui::test]
    fn edit_copy_and_select_all_reach_a_focused_diff(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("edit-menu-diff", cx);
        let main = workbench(window, cx).read_with(cx, |view, _| view.surface.clone());
        select_all_and_copy(window, &main, "rows.slice", cx);

        let evolution = evolution_step(&model, window, cx);
        select_all_and_copy(
            window,
            &evolution,
            "visibleRange(viewport, rows.length)",
            cx,
        );
    }

    #[gpui::test]
    fn a_two_finger_click_keeps_the_split_diff_menu_open(cx: &mut TestAppContext) {
        use crate::diff::model::{GAP_H, HEADER_H, LINE_H, PAD_H};
        use gpui::{Modifiers, MouseButton, ScrollDelta, ScrollEvent, VisualTestContext};

        let (_dir, model, window) = mock_workbench("split-diff-menu", cx);
        let view = workbench(window, cx);
        view.update(cx, |view, cx| {
            view.set_layout(crate::app::DiffLayout::Split, cx)
        });
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(gpui::size(px(1280.), px(820.)));
        cx.run_until_parked();
        let diff = cx.debug_bounds("diff-viewport").unwrap();
        // The first replacement, on each side. At half points GPUI can
        // round the menu's corner just past the stationary pointer.
        let y = diff.top() + px(HEADER_H + PAD_H + GAP_H + 1.5 * LINE_H);
        for x in [diff.left() + px(120.5), diff.center().x + px(120.5)] {
            let at = point(x, y);
            cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::none());
            assert!(sections(&model, &mut cx)
                .iter()
                .flatten()
                .any(|item| item.id == "diff.restoreLine"));

            cx.simulate_event(ScrollEvent {
                position: at,
                delta: ScrollDelta::Pixels(point(px(0.), px(0.))),
                ..Default::default()
            });
            assert!(model.read_with(&cx, |m, _| m.menu.is_some()));

            // Scrolling outside the menu still dismisses it.
            cx.simulate_event(ScrollEvent {
                position: at - point(px(10.), px(10.)),
                delta: ScrollDelta::Pixels(point(px(0.), px(-20.))),
                ..Default::default()
            });
            assert!(model.read_with(&cx, |m, _| m.menu.is_none()));
        }
    }

    #[gpui::test]
    fn switching_tabs_dismisses_the_previous_repos_file_menu(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("file-menu-tab-switch", cx);
        let items = menu_for(&model, window, on_header(VIEWPORT), cx);
        assert!(items.contains(&"diff.restoreFile"));
        model.update(cx, |model, cx| {
            model.new_tab(cx);
            assert!(model.menu.is_none());
        });
    }

    #[gpui::test]
    fn discarding_from_an_open_menu_preserves_an_edit_saved_since(cx: &mut TestAppContext) {
        use jiji_core::RepoBackend as _;

        let dir = crate::testing::scratch("discard-after-save");
        let repo = crate::testing::jj_repo(&dir, "repo");
        let root = Path::new(&repo);
        let path = root.join("notes.txt");
        let base = "first\n1\n2\n3\n4\n5\n6\n7\n8\nlast\n";
        std::fs::write(&path, base).unwrap();
        let backend = jiji_core::JjBackend::default();
        let parent = backend.refresh(root).unwrap().working_copy;
        backend.new_change(root, &parent).unwrap();

        let reviewed = base.replace("first", "reviewed").replace("last", "another edit");
        std::fs::write(&path, &reviewed).unwrap();
        let model = crate::testing::install(&dir, cx);
        // Drive refresh explicitly so the filesystem watcher cannot race the menu.
        model.update(cx, |model, cx| {
            model.plant_repo(backend.refresh(root).unwrap(), cx)
        });
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();

        let target = DiffTarget {
            path: Some("notes.txt".into()),
            new_no: Some(1),
            ..DiffTarget::default()
        };
        menu_for(&model, window, target.clone(), cx);
        let actions: Vec<_> = sections(&model, cx)
            .into_iter()
            .flatten()
            .filter(|item| {
                matches!(
                    item.id,
                    "diff.restoreLine" | "diff.restoreHunk" | "diff.restoreFile"
                )
            })
            .map(|item| item.action.unwrap())
            .collect();
        assert_eq!(actions.len(), 3);

        // The replacement has identical hunk coordinates and the same change ID.
        let saved = reviewed.replace("reviewed", "just saved in the editor");
        std::fs::write(&path, &saved).unwrap();
        for action in actions {
            model.update(cx, |model, cx| model.run_action(action, cx));
            cx.run_until_parked();
            assert_eq!(std::fs::read_to_string(&path).unwrap(), saved);
            model.read_with(cx, |model, _| {
                assert!(model
                    .ui()
                    .error
                    .as_ref()
                    .unwrap()
                    .message
                    .contains("rewritten"));
                assert!(model.ui().last_mutation.is_none());
            });
        }

        model.update(cx, |model, cx| {
            model.apply_snapshot(Arc::new(backend.refresh(root).unwrap()), cx)
        });
        cx.run_until_parked();
        menu_for(&model, window, target, cx);
        let current_hunk = sections(&model, cx)
            .into_iter()
            .flatten()
            .find(|item| item.id == "diff.restoreHunk")
            .unwrap();
        model.update(cx, |model, cx| {
            model.run_action(current_hunk.action.unwrap(), cx)
        });
        cx.run_until_parked();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            base.replace("last", "another edit")
        );
    }

    #[gpui::test]
    fn whitespace_view_is_read_only_and_split_returns_to_exact_lines(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("ignore-whitespace", cx);
        let view = workbench(window, cx);
        view.update(cx, |view, cx| {
            view.diff.ignore_whitespace = true;
            view.sync_diff(cx);
        });
        cx.run_until_parked();
        let menu = menu_for(&model, window, on_line(VIEWPORT, 39), cx);
        assert!(menu.contains(&"diff.copyPath"));
        assert!(changing(&menu).is_empty());
        model.update(cx, |model, cx| {
            model.close_menu(cx);
            model.open_evolution(model.ui().selected_node.clone().unwrap(), cx);
        });
        cx.run_until_parked();
        model.update(cx, |model, cx| {
            model.send_intent(
                crate::app::UiIntent::Split {
                    into: false,
                    pick: None,
                },
                cx,
            );
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.app.read(cx).ui().evolution.is_none());
            assert!(view.diff.fresh());
            assert!(view.diff.loaded.as_ref().unwrap().0.editable());
            assert!(view.split_picks().is_some());
        });
    }

    #[gpui::test]
    fn a_conflict_opens_the_editable_file_over_any_comparison(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("open-conflict", cx);
        let view = workbench(window, cx);
        view.update(cx, |view, cx| {
            view.diff.ignore_whitespace = true;
            view.set_compare(CompareMode::Trunk, cx);
        });
        model.update(cx, |m, cx| {
            m.open_annotate(m.ui().selected_node.clone().unwrap(), VIEWPORT.into(), cx);
        });
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            m.reveal_file("pmwzqkvt".into(), Some(CONFLICTED.into()), cx)
        });
        cx.run_until_parked();
        view.read_with(cx, |view, cx| {
            assert!(view.app.read(cx).ui().annotate.is_none());
            let key = &view.diff.loaded.as_ref().unwrap().0;
            assert!(view.diff.fresh() && key.editable());
            assert_eq!(key.id, "pmwzqkvt");
            assert!(view
                .surface
                .read(cx)
                .files()
                .iter()
                .any(|f| f.has_conflict && f.path == CONFLICTED));
        });
    }

    #[gpui::test]
    fn a_diff_that_is_not_the_one_asked_for_offers_nothing_to_change(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("stale-diff-menu");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();

        // The working copy's own diff, read at the operation on screen.
        let fresh = menu_for(&model, window, on_line(VIEWPORT, 39), cx);
        assert_eq!(
            changing(&fresh),
            [
                "diff.pick",
                "diff.restoreLine",
                "diff.restoreHunk",
                "diff.restoreFile"
            ]
        );

        // Another change selected, its diff still being read: the working
        // copy's stays on screen, dimmed, and offers nothing to change —
        // the bare surface's menu, with the selection still copying.
        model.update(cx, |model, cx| {
            model.select_node(Some("pmwzqkvt".into()), cx)
        });
        let loading = menu_for(&model, window, on_line(VIEWPORT, 39), cx);
        assert!(
            loading.iter().all(|id| !id.starts_with("diff.")),
            "{loading:?}"
        );
        assert!(loading.contains(&"copy.selection") && loading.contains(&"app.refresh"));
        cx.run_until_parked();
        let conflicted = menu_for(&model, window, on_header(CONFLICTED), cx);
        assert_eq!(
            changing(&conflicted),
            ["diff.resolve", "diff.moveFile", "diff.restoreFile"]
        );

        // A new operation lands and reading the diff at it fails: the diff
        // on screen was read at the previous operation, so it offers
        // nothing to change until a read at this one succeeds.
        let next = model.read_with(cx, |model, _| {
            let backend = model.host.backend();
            backend
                .describe(Path::new(&repo), "lwnouzpy", "elsewhere")
                .unwrap();
            backend.open(Path::new(&repo)).unwrap()
        });
        let (jj, away) = (Path::new(&repo).join(".jj"), dir.join("jj-away"));
        std::fs::rename(&jj, &away).unwrap();
        model.update(cx, |model, cx| model.apply_snapshot(Arc::new(next), cx));
        cx.run_until_parked();
        let failed = workbench(window, cx).read_with(cx, |view, _| view.diff.error.clone());
        assert!(failed.is_some());
        let stale = menu_for(&model, window, on_header(CONFLICTED), cx);
        assert!(stale.iter().all(|id| !id.starts_with("diff.")), "{stale:?}");

        std::fs::rename(&away, &jj).unwrap();
        workbench(window, cx).update(cx, |view, cx| view.retry_diff(cx));
        cx.run_until_parked();
        let retried = menu_for(&model, window, on_header(CONFLICTED), cx);
        assert_eq!(
            changing(&retried),
            ["diff.resolve", "diff.moveFile", "diff.restoreFile"]
        );

        // A comparison asked for while the change's own diff is on screen:
        // nothing to change while it loads, and only reading once it is
        // there — a comparison's hunks are not the change's own.
        workbench(window, cx).update(cx, |view, cx| view.set_compare(CompareMode::Trunk, cx));
        let comparing = menu_for(&model, window, on_header(CONFLICTED), cx);
        assert!(
            comparing.iter().all(|id| !id.starts_with("diff.")),
            "{comparing:?}"
        );
        cx.run_until_parked();
        let compared = workbench(window, cx).read_with(cx, |view, _| {
            let (key, diff) = view.diff.loaded.clone().expect("the comparison loaded");
            assert!(key.from.is_some() && view.diff.fresh());
            diff.files[0].path.clone()
        });
        let reading = menu_for(&model, window, on_header(&compared), cx);
        assert!(reading.contains(&"diff.copyPath"), "{reading:?}");
        assert!(changing(&reading).is_empty(), "{reading:?}");
    }

    #[gpui::test]
    fn a_diff_that_lands_after_the_selection_moved_on_is_never_shown(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("late-diff");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let select = |id: &str, cx: &mut TestAppContext| {
            model.update(cx, |model, cx| model.select_node(Some(id.into()), cx));
        };
        // B has been read before. A has not: asking for it starts the read
        // its selection will wait on.
        select("mvkortsq", cx);
        cx.run_until_parked();
        let unread = model.update(cx, |model, cx| {
            let op = model.snapshot().unwrap().operations[0].id.clone();
            let key = crate::app::DiffKey {
                ignore_whitespace: false,
                repo: repo.clone(),
                op,
                from: None,
                id: "pmwzqkvt".into(),
            };
            matches!(model.fetch_diff(key, cx), crate::app::DiffRead::Pending(_))
        });
        assert!(unread);
        // A is chosen, then B before A's read comes back: B is on screen at
        // once, and A, landing after, stays off it.
        select("pmwzqkvt", cx);
        select("mvkortsq", cx);
        cx.run_until_parked();
        workbench(window, cx).read_with(cx, |view, _| {
            let (key, diff) = view.diff.loaded.clone().expect("a diff is on screen");
            assert_eq!(
                (key.id.as_str(), diff.id.as_str()),
                ("mvkortsq", "mvkortsq")
            );
            assert!(view.diff.fresh());
        });
    }

    #[gpui::test]
    fn a_change_far_down_a_long_history_scrolls_just_into_view_at_either_density(
        cx: &mut TestAppContext,
    ) {
        use crate::logic::graph::{RowDensity, NODE_ROW_HEIGHT, NODE_ROW_HEIGHT_CLASSIC};
        use jiji_core::snapshot::{GraphNode, NodeKind};

        let dir = crate::testing::scratch("graph-long");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        // A thousand changes in one line of history, newest first.
        let mut snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        let template = snapshot.nodes[1].clone();
        snapshot.nodes = (0..1000)
            .map(|i| GraphNode {
                id: format!("change{i}"),
                change_id: format!("change{i}"),
                commit_id: format!("commit{i}"),
                description: format!("Change {i}"),
                kind: NodeKind::Mutable,
                parents: (i < 999)
                    .then(|| format!("change{}", i + 1))
                    .into_iter()
                    .collect(),
                elided_parents: vec![],
                bookmarks: vec![],
                ..template.clone()
            })
            .collect();
        snapshot.nodes[999].kind = NodeKind::Immutable;
        snapshot.nodes[999].held = false;
        snapshot.workstreams = vec![jiji_core::snapshot::WorkstreamSummary {
            id: "long".into(),
            title: "Long stack".into(),
            node_ids: snapshot.nodes[..999].iter().map(|n| n.id.clone()).collect(),
            bookmark: None,
            is_active: true,
            behind_trunk: 0,
        }];
        snapshot.bookmarks.clear();
        snapshot.working_copy = "change0".into();
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        assert_eq!(
            workbench(window, cx).read_with(cx, |v, _| v.density),
            RowDensity::Compact
        );

        let scrolled = |cx: &mut TestAppContext| {
            workbench(window, cx).read_with(cx, |view, _| {
                let top: f32 = (-view.scroll.offset().y).into();
                let viewport: f32 = view.scroll.bounds().size.height.into();
                (top, viewport)
            })
        };
        assert_eq!(scrolled(cx).0, 0.);
        // The 901st row comes up from below: just far enough to show it
        // whole at the bottom.
        model.update(cx, |model, cx| {
            model.select_node(Some("change900".into()), cx)
        });
        cx.run_until_parked();
        let (top, viewport) = scrolled(cx);
        assert!(viewport > 0.);
        assert_eq!(top, super::GRAPH_PAD_Y + 901. * NODE_ROW_HEIGHT - viewport);

        // Taller rows: the same change sits further down, and is shown
        // again where it now is.
        workbench(window, cx).update(cx, |view, cx| view.set_density(RowDensity::Classic, cx));
        cx.run_until_parked();
        let (top, viewport) = scrolled(cx);
        assert_eq!(
            top,
            super::GRAPH_PAD_Y + 901. * NODE_ROW_HEIGHT_CLASSIC - viewport
        );

        // Focus keeps its own header in the calculation, then makes extra
        // room for the base heading. Hitboxes exist only for drawn rows.
        crate::testing::press(window.into(), "w", cx);
        let (top, viewport) = scrolled(cx);
        assert_eq!(
            top,
            super::graph::focus_offset(false) + 901. * NODE_ROW_HEIGHT_CLASSIC - viewport
        );
        let visible = |cx: &mut TestAppContext, id: &str| {
            workbench(window, cx).read_with(cx, |v, _| {
                let rows = v.drag.rows.borrow();
                assert!(rows.len() < 40, "built {} rows", rows.len());
                let bounds = rows
                    .iter()
                    .find(|(key, _)| key == id)
                    .expect("visible row")
                    .1;
                assert!(bounds.top() >= v.scroll.bounds().top());
                assert!(bounds.bottom() <= v.scroll.bounds().bottom());
            });
        };
        visible(cx, "change900");
        model.update(cx, |m, cx| m.select_node(Some("change998".into()), cx));
        cx.run_until_parked();
        crate::testing::press(window.into(), "down", cx);
        let (top, viewport) = scrolled(cx);
        assert_eq!(
            top,
            super::graph::focus_offset(true) + 1000. * NODE_ROW_HEIGHT_CLASSIC - viewport
        );
        visible(cx, "change999");
        workbench(window, cx).update(cx, |v, cx| v.set_density(RowDensity::Compact, cx));
        cx.run_until_parked();
        visible(cx, "change999");
        model.update(cx, |m, cx| m.select_node(Some("change0".into()), cx));
        cx.run_until_parked();
        assert_eq!(scrolled(cx).0, 0.);
        visible(cx, "change0");
    }

    #[gpui::test]
    fn a_large_set_of_sibling_lanes_is_windowed_and_the_last_lane_can_take_focus(
        cx: &mut TestAppContext,
    ) {
        let dir = crate::testing::scratch("focus-many");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let mut snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        let template = snapshot.nodes[1].clone();
        snapshot.bookmarks.clear();
        snapshot.nodes.clear();
        snapshot.workstreams.clear();
        for i in 0..300 {
            let id = format!("change{i}");
            snapshot.nodes.push(jiji_core::snapshot::GraphNode {
                id: id.clone(),
                change_id: id.clone(),
                commit_id: format!("commit{i}"),
                description: format!("Change {i}"),
                parents: vec![],
                elided_parents: vec![],
                bookmarks: vec![],
                ..template.clone()
            });
            snapshot
                .workstreams
                .push(jiji_core::snapshot::WorkstreamSummary {
                    id: format!("lane{i}"),
                    title: format!("Lane {i}"),
                    node_ids: vec![id],
                    bookmark: None,
                    is_active: i == 0,
                    behind_trunk: 0,
                });
        }
        snapshot.working_copy = "change0".into();
        model.update(cx, |m, cx| m.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        crate::testing::press(window.into(), "w", cx);
        let view = workbench(window, cx);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        assert!(visual.debug_bounds("focus-sibling-1").is_some());
        assert!(visual.debug_bounds("focus-sibling-299").is_none());
        view.update(&mut visual, |view, cx| {
            let max = view.scroll.max_offset();
            view.scroll.set_offset(point(px(0.), -max.y));
            cx.notify();
        });
        visual.run_until_parked();
        assert!(visual.debug_bounds("focus-sibling-1").is_none());
        let last = visual
            .debug_bounds("focus-sibling-299")
            .expect("last sibling");
        visual.simulate_click(last.center(), gpui::Modifiers::none());
        visual.run_until_parked();
        view.read_with(&visual, |view, _| {
            assert_eq!(view.focus_model.as_ref().unwrap().0, "lane299");
            assert_eq!(view.scroll.offset().y, px(0.));
        });
        assert!(visual.debug_bounds("focus-sibling-0").is_some());
    }

    /// Whether `handle` has the keys in `window`.
    fn has_keys(
        window: WindowHandle<Shell>,
        handle: impl Fn(&super::WorkbenchView) -> gpui::FocusHandle,
        cx: &mut TestAppContext,
    ) -> bool {
        let view = workbench(window, cx);
        window
            .update(cx, |_, window, cx| handle(view.read(cx)).is_focused(window))
            .unwrap()
    }

    /// Tab from wherever the keys are until `handle` has them.
    fn tab_to(
        window: WindowHandle<Shell>,
        handle: impl Fn(&super::WorkbenchView) -> gpui::FocusHandle + Copy,
        cx: &mut TestAppContext,
    ) {
        for _ in 0..40 {
            if has_keys(window, handle, cx) {
                return;
            }
            crate::testing::press(window.into(), "tab", cx);
        }
        panic!("Tab never got there");
    }

    #[gpui::test]
    fn the_file_tree_is_one_stop_its_keys_travel_and_fold(cx: &mut TestAppContext) {
        let (_dir, _model, window) = mock_workbench("keyboard-tree", cx);
        let keys = window.into();
        let tree = |view: &super::WorkbenchView| view.diff.tree_focus.clone();
        tab_to(window, tree, cx);
        // The ring rides the row the keys start from, the file being read.
        let view = workbench(window, cx);
        window
            .update(cx, |_, window, cx| {
                let focus = view.read(cx).diff.tree_focus.clone();
                assert!(crate::ui::keyboard_on(&focus, window));
            })
            .unwrap();
        // ↓ from the file being read to the next folder; Return folds it,
        // Space opens it again.
        crate::testing::press(keys, "down", cx);
        let folder = view.read_with(cx, |view, _| view.diff.tree_cursor.clone().unwrap());
        assert_eq!(folder, "src/lib/styles");
        let folded = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| view.diff.tree_collapsed.contains(&folder))
        };
        crate::testing::press(keys, "enter", cx);
        assert!(folded(cx));
        crate::testing::press(keys, "space", cx);
        assert!(!folded(cx));
        // Shift-Tab leaves the tree for the control before it; Tab is back.
        crate::testing::press(keys, "shift-tab", cx);
        assert!(!has_keys(window, tree, cx));
        crate::testing::press(keys, "tab", cx);
        assert!(has_keys(window, tree, cx));
    }

    #[gpui::test]
    fn hiding_navigation_hands_the_keys_to_the_diff(cx: &mut TestAppContext) {
        use gpui::Focusable as _;

        let (_dir, model, window) = mock_workbench("full-width-keys", cx);
        let view = workbench(window, cx);
        let keys = window.into();
        let (stops, diff) = view.read_with(cx, |v, cx| {
            (
                [
                    v.focus.clone(),
                    v.graph_focus.clone(),
                    v.divider_focus.clone(),
                    v.diff.tree_focus.clone(),
                    v.diff.tree_divider.clone(),
                ],
                v.surface.focus_handle(cx),
            )
        });
        for stop in stops {
            window.update(cx, |_, w, cx| w.focus(&stop, cx)).unwrap();
            crate::testing::press(keys, "cmd-shift-b", cx);
            assert!(model.read_with(cx, |m, _| m.graph_collapsed));
            assert!(window.update(cx, |_, w, _| diff.is_focused(w)).unwrap());
            crate::testing::press(keys, "]", cx);
            assert_eq!(view.read_with(cx, |v, _| v.diff.active_file), 1);
            crate::testing::press(keys, "cmd-shift-b", cx);
            assert!(!model.read_with(cx, |m, _| m.graph_collapsed));
            crate::testing::press(keys, "[", cx);
            assert_eq!(view.read_with(cx, |v, _| v.diff.active_file), 0);
        }
        // A live query stays editable when the diff gains space.
        crate::testing::press(keys, "cmd-f", cx);
        crate::testing::press(keys, "cmd-shift-b", cx);
        let mut cx = gpui::VisualTestContext::from_window(keys, cx);
        cx.simulate_input("row");
        cx.run_until_parked();
        assert!(view.read_with(&cx, |v, cx| v.surface.read(cx).find_position().1) > 1);
    }

    #[gpui::test]
    fn the_keys_keep_working_after_hiding_files_or_returning_to_a_wide_diff(
        cx: &mut TestAppContext,
    ) {
        use gpui::Focusable as _;
        let (_dir, model, window) = mock_workbench("restore-wide-diff", cx);
        let keys = window.into();
        let view = workbench(window, cx);
        tab_to(window, |v| v.diff.tree_focus.clone(), cx);
        window
            .update(cx, |_, w, cx| {
                view.update(cx, |v, cx| {
                    v.take_diff_intent(crate::app::UiIntent::FileTree, w, cx)
                });
            })
            .unwrap();
        cx.run_until_parked();
        crate::testing::press(keys, "]", cx);
        assert_eq!(view.read_with(cx, |v, _| v.diff.active_file), 1);
        crate::testing::press(keys, "cmd-shift-b", cx);
        crate::testing::press(keys, "cmd-2", cx);
        crate::testing::press(keys, "cmd-1", cx);
        assert!(model.read_with(cx, |m, _| m.graph_collapsed));
        let restored = workbench(window, cx);
        let focus = restored.read_with(cx, |v, cx| v.surface.focus_handle(cx));
        assert!(window.update(cx, |_, w, _| focus.is_focused(w)).unwrap());
        crate::testing::press(keys, "]", cx);
        assert_eq!(restored.read_with(cx, |v, _| v.diff.active_file), 1);
        // Escape closes the selected change. The inspector still accepts
        // j/k, then the next diff accepts paging and file jumps again.
        crate::testing::press(keys, "escape", cx);
        assert!(model.read_with(cx, |m, _| m.ui().selected_node.is_none()));
        crate::testing::press(keys, "j", cx);
        assert!(model.read_with(cx, |m, _| m.ui().selected_node.is_some()));
        assert!(window.update(cx, |_, w, _| focus.is_focused(w)).unwrap());
    }

    #[gpui::test]
    fn compact_diff_keeps_its_reading_area_in_both_layouts(cx: &mut TestAppContext) {
        use crate::app::DiffLayout;
        let (_dir, model, window) = mock_workbench("reading-area", cx);
        let view = workbench(window, cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        model.update(&mut cx, |m, cx| m.select_node(Some("lwnouzpy".into()), cx));
        for (width, height, unified, split) in [
            (980., 640., 615., 615.),
            (1360., 850., 920., 986.),
            (1600., 900., 1155., 1166.),
        ] {
            cx.simulate_resize(gpui::size(px(width), px(height)));
            for (layout, min_width) in [(DiffLayout::Unified, unified), (DiffLayout::Split, split)]
            {
                view.update(&mut cx, |v, cx| v.set_layout(layout, cx));
                cx.run_until_parked();
                let code = cx.debug_bounds("diff-viewport").unwrap();
                let files = cx.debug_bounds("file-tree").unwrap();
                assert!(files.right() < code.left());
                assert!(
                    code.size.width >= px(min_width),
                    "{layout:?} at {width}: {code:?}"
                );
                assert!(
                    code.size.height >= px(height - 124.),
                    "{layout:?} at {width}: {code:?}"
                );
                assert_eq!(code.right(), px(width));
                assert_eq!(code.bottom(), files.bottom());
                view.read_with(&cx, |v, cx| {
                    assert_eq!(v.surface.read(cx).font_size, 12);
                    assert_eq!(v.density, crate::logic::graph::RowDensity::Compact);
                    assert_eq!(v.scroll.bounds().size.height, px(v.graph_viewport));
                });
            }
        }
    }

    #[gpui::test]
    fn find_never_covers_or_shortens_the_diff(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("toolbar-find", cx);
        let view = workbench(window, cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        for (width, range) in [(1360., false), (980., false), (980., true)] {
            cx.simulate_resize(gpui::size(px(width), px(640.)));
            if range {
                model.update(&mut cx, |m, cx| m.extend_selection("mvkortsq".into(), cx));
            }
            cx.run_until_parked();
            let initial = cx.debug_bounds("diff-viewport").unwrap();
            cx.simulate_keystrokes("cmd-f");
            cx.simulate_input("row");
            cx.run_until_parked();
            let search = cx.debug_bounds("find-bar").unwrap();
            let code = cx.debug_bounds("diff-viewport").unwrap();
            assert!(search.bottom() <= code.top() && search.left() >= code.left());
            assert!(search.size.width >= px(230.) && search.right() < code.right());
            assert!(code.size.height >= initial.size.height);
            let position = |cx: &gpui::VisualTestContext| {
                view.read_with(cx, |v, cx| v.surface.read(cx).find_position())
            };
            assert!(position(&cx).1 > 1);
            cx.simulate_keystrokes("enter");
            assert_eq!(position(&cx).0, 1);
            cx.simulate_keystrokes("shift-enter");
            assert_eq!(position(&cx).0, 0);
            cx.simulate_keystrokes("escape");
            cx.run_until_parked();
            assert!(cx.debug_bounds("find-bar").is_none());
            assert_eq!(cx.debug_bounds("diff-viewport").unwrap(), initial);
        }
    }

    #[gpui::test]
    fn dragging_the_tree_divider_changes_only_navigation_height(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton::Left};
        let (dir, _model, window) = mock_workbench("tree-height", cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(gpui::size(px(1360.), px(850.)));
        cx.run_until_parked();
        let before = cx.debug_bounds("diff-viewport").unwrap();
        let divider = cx.debug_bounds("tree-divider").unwrap();
        let from = divider.center();
        let to = point(from.x, from.y + px(85.));
        cx.simulate_mouse_move(from, None, Modifiers::none());
        cx.simulate_mouse_down(from, Left, Modifiers::none());
        cx.simulate_mouse_move(to, Left, Modifiers::none());
        cx.simulate_mouse_up(to, Left, Modifiers::none());
        cx.run_until_parked();
        let after = cx.debug_bounds("tree-divider").unwrap();
        assert!((after.center().y - to.y).abs() <= px(1.));
        assert_eq!(cx.debug_bounds("diff-viewport").unwrap(), before);
        let store = crate::store::Store::at(dir.join("data"));
        assert_eq!(store.pref::<f32>("pane.filetree"), None);
        assert_eq!(
            store.pref::<f32>("pane.files_height"),
            Some(f32::from(before.bottom() - after.bottom()))
        );
    }

    #[gpui::test]
    fn file_navigation_follows_the_available_width_and_keeps_fold_state(cx: &mut TestAppContext) {
        let (_dir, _model, window) = mock_workbench("fold-and-resize", cx);
        let view = workbench(window, cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        let resize = |cx: &mut gpui::VisualTestContext, width| {
            cx.simulate_resize(gpui::size(px(width), px(640.)));
            cx.run_until_parked();
        };
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let target = cx.debug_bounds(selector).expect("control is visible");
            cx.simulate_click(target.center(), gpui::Modifiers::none());
            cx.run_until_parked();
        };

        resize(&mut cx, 1400.);
        let menu = cx.debug_bounds("files-button").unwrap();
        let fold = cx.debug_bounds("fold-tree").unwrap();
        assert_eq!(menu.center().y, fold.center().y);
        assert!(menu.right() < fold.left());
        view.update(&mut cx, |v, cx| {
            v.tree_key(super::diffpane::TreeKey::Down, cx)
        });
        click(&mut cx, "fold-tree");
        view.read_with(&cx, |v, _| {
            assert_eq!(v.diff.tree_collapsed.len(), 1);
            assert!(v.diff.tree_collapsed.contains("src/lib"));
            assert!(v.diff.tree_cursor.is_none());
        });

        // An explicit third column is remembered. A split diff or a
        // narrow window moves files back under the graph without losing
        // the folds or the user's docking preference.
        let left = cx.debug_bounds("diff-viewport").unwrap().left();
        assert!(menu.right() < left);
        click(&mut cx, "dock-tree");
        for (layout, beside) in [
            (crate::app::DiffLayout::Unified, true),
            (crate::app::DiffLayout::Split, false),
            (crate::app::DiffLayout::Unified, true),
        ] {
            view.update(&mut cx, |v, cx| v.set_layout(layout, cx));
            cx.run_until_parked();
            assert!(cx.debug_bounds("fold-tree").is_some());
            assert_eq!(
                cx.debug_bounds("files-button").unwrap().left() >= left,
                beside
            );
            assert_eq!(
                cx.debug_bounds("diff-viewport").unwrap().left() > left,
                beside
            );
            assert!(view.read_with(&cx, |v, _| v.diff.tree_on
                && v.diff.tree_collapsed.contains("src/lib")));
        }

        resize(&mut cx, 980.);
        assert!(cx.debug_bounds("fold-tree").is_some());
        assert!(cx.debug_bounds("dock-tree").is_none());
        assert!(
            cx.debug_bounds("files-button").unwrap().right()
                < cx.debug_bounds("diff-viewport").unwrap().left()
        );
        // A full-width diff still has a jump menu.
        cx.simulate_keystrokes("cmd-shift-b");
        cx.run_until_parked();
        assert!(cx.debug_bounds("fold-tree").is_none());
        assert_eq!(
            cx.debug_bounds("diff-viewport").unwrap().left(),
            px(crate::theme::RAIL_W)
        );
        click(&mut cx, "files-button");
        assert!(cx.debug_bounds("files-menu").is_some());
        cx.simulate_keystrokes("escape cmd-shift-b");
        resize(&mut cx, 1400.);
        assert!(cx.debug_bounds("files-menu").is_none());
        assert!(view.read_with(&cx, |v, _| v.diff.tree_on));
        assert!(cx.debug_bounds("files-button").unwrap().left() >= left);
        click(&mut cx, "dock-tree");
        assert!(cx.debug_bounds("files-button").unwrap().right() < left);
        click(&mut cx, "fold-tree");
        assert!(view.read_with(&cx, |v, _| v.diff.tree_collapsed.is_empty()));
    }

    #[gpui::test]
    fn narrow_ranges_keep_files_out_of_the_way_of_the_actions(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("range-layout", cx);
        let view = workbench(window, cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(gpui::size(px(980.), px(640.)));
        model.update(&mut cx, |m, cx| m.extend_selection("mvkortsq".into(), cx));
        for width in [400., 610.] {
            view.update(&mut cx, |v, cx| {
                v.graph_width = Some(width);
                cx.notify();
            });
            cx.run_until_parked();
            let label = cx.debug_bounds("range-span").unwrap();
            let menu = cx.debug_bounds("files-button").unwrap();
            assert!(menu.top() > label.bottom());
            assert!(menu.right() < label.left());
            let code = cx.debug_bounds("diff-viewport").unwrap();
            let rows = if width == 400. { 1. } else { 2. };
            assert!(
                code.top() <= px(crate::theme::TITLEBAR_H + crate::theme::TOOLBAR_H * rows + 1.)
            );
        }
    }

    #[gpui::test]
    fn narrow_change_actions_remain_in_the_more_menu(cx: &mut TestAppContext) {
        let (_dir, _model, window) = mock_workbench("narrow-more", cx);
        let view = workbench(window, cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        cx.simulate_resize(gpui::size(px(980.), px(640.)));
        view.update(&mut cx, |v, cx| {
            v.graph_width = Some(610.);
            cx.notify();
        });
        cx.run_until_parked();
        for (item, tray) in [
            ("more-bookmark", super::header::Tray::Bookmark),
            ("more-split", super::header::Tray::Split),
        ] {
            for selector in ["action-more", item] {
                let at = cx.debug_bounds(selector).unwrap().center();
                cx.simulate_click(at, gpui::Modifiers::none());
                cx.run_until_parked();
            }
            view.read_with(&cx, |v, _| assert_eq!(v.header.tray, tray));
            cx.simulate_keystrokes("escape");
        }
    }

    #[gpui::test]
    fn an_annotate_origin_is_followed_from_the_keyboard(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("keyboard-annotate", cx);
        let keys = window.into();
        let working = model.read_with(cx, |model, _| {
            model.snapshot().unwrap().working_copy.clone()
        });
        model.update(cx, |model, cx| {
            model.open_annotate(working, VIEWPORT.into(), cx)
        });
        cx.run_until_parked();
        let lines = |view: &super::WorkbenchView| view.annotate.focus.clone();
        tab_to(window, lines, cx);
        let view = workbench(window, cx);
        // Where each run of one origin's lines begins, and its origin.
        let runs: Vec<(usize, String)> = view.read_with(cx, |view, _| {
            let data = view.annotate.data.clone().expect("the file is annotated");
            super::annotate::run_starts(&data)
                .map(|at| (at, data.origins[data.lines[at].origin as usize].id.clone()))
                .collect()
        });
        assert!(runs.len() > 1, "{runs:?}");
        // ↓ lands on the first run, then steps to the next; ↑ steps back.
        let cursor = |cx: &mut TestAppContext| view.read_with(cx, |view, _| view.annotate.cursor);
        crate::testing::press(keys, "down", cx);
        assert_eq!(cursor(cx), Some(runs[0].0));
        crate::testing::press(keys, "down down up", cx);
        assert_eq!(cursor(cx), Some(runs[1].0));
        // Return goes to the change the run came from.
        crate::testing::press(keys, "enter", cx);
        model.read_with(cx, |model, _| {
            assert_eq!(
                model.ui().selected_node.as_deref(),
                Some(runs[1].1.as_str())
            );
        });
    }

    #[gpui::test]
    fn a_rewrite_moves_the_rows_it_moved_then_holds_still(cx: &mut TestAppContext) {
        use std::time::Duration;

        let (_dir, model, window) = mock_workbench("graph-motion", cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        let top = |id: &str, cx: &mut gpui::VisualTestContext| {
            let selector: &'static str = format!("graph-row-{id}").leak();
            cx.debug_bounds(selector)
                .map(|bounds| f32::from(bounds.top()))
        };
        let frame = |ms: u64, cx: &mut gpui::VisualTestContext| {
            cx.executor().advance_clock(Duration::from_millis(ms));
            cx.update(|window, cx| window.simulate_next_frame(cx))
        };
        let abandon = |id: &'static str, cx: &mut gpui::VisualTestContext| {
            model.update(cx, |model, cx| {
                model
                    .mutate(cx, move |backend, path| backend.abandon_change(path, id))
                    .detach()
            });
            cx.run_until_parked();
        };
        let before = top("mvkortsq", &mut cx).expect("the row is drawn");

        // With motion: abandoning the change above it moves the row up,
        // from where it stood, and the abandoned row folds away.
        cx.update(|_, cx| cx.set_reduce_motion(false));
        abandon("lwnouzpy", &mut cx);
        assert_eq!(top("mvkortsq", &mut cx), Some(before));
        frame(16, &mut cx);
        cx.run_until_parked();
        frame(50, &mut cx);
        cx.run_until_parked();
        let partway = top("mvkortsq", &mut cx).unwrap();
        frame(120, &mut cx);
        cx.run_until_parked();
        let after = top("mvkortsq", &mut cx).unwrap();
        assert!(
            after < partway && partway < before,
            "{after} < {partway} < {before}"
        );
        // Then it holds still, asking for nothing.
        assert_eq!(
            frame(16, &mut cx),
            0,
            "a settled graph keeps asking for frames"
        );

        // Under Reduce Motion a rewrite is in place on the frame it lands.
        cx.update(|_, cx| cx.set_reduce_motion(true));
        let moving = top("nzpwlxvr", &mut cx).unwrap();
        abandon("mvkortsq", &mut cx);
        assert_eq!(top("nzpwlxvr", &mut cx), Some(after));
        assert!(moving > after);
        assert_eq!(frame(16, &mut cx), 0);
    }

    #[gpui::test]
    fn file_drafts_survive_navigation_and_keep_their_original_save_guard(cx: &mut TestAppContext) {
        use jiji_core::RepoBackend as _;
        let dir = crate::testing::scratch("file-drafts");
        let repo = crate::testing::jj_repo(&dir, "files");
        let root = Path::new(&repo);
        let path = root.join("code.rs");
        std::fs::write(&path, "first").unwrap();
        let backend = jiji_core::JjBackend::default();
        let snapshot = backend.refresh(root).unwrap();
        let model = crate::testing::install(&dir, cx);
        model.update(cx, |m, cx| m.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let view = workbench(window, cx);
        let keys = window.into();
        crate::testing::press(keys, "cmd-shift-i", cx);
        assert!(model.read_with(cx, |m, _| m.ui().file_panel.is_some()));
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.edit_version(window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        crate::testing::press(keys, "cmd-a", cx);
        cx.simulate_input(keys, "saved");
        cx.run_until_parked();
        crate::testing::press(keys, "cmd-s", cx);
        assert_eq!(std::fs::read(&path).unwrap(), b"saved");
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.edit_version(window, cx));
            })
            .unwrap();
        cx.run_until_parked();
        cx.simulate_input(keys, " draft");
        cx.run_until_parked();
        let original = model.read_with(cx, |m, _| {
            m.ui().file_drafts.values().next().unwrap().0.clone()
        });
        crate::testing::press(keys, "escape", cx);
        std::fs::write(&path, "outside").unwrap();
        let snapshot = backend.refresh(root).unwrap();
        model.update(cx, |m, cx| m.apply_snapshot(Arc::new(snapshot), cx));
        cx.run_until_parked();
        view.update(cx, |v, cx| v.toggle_file_panel(cx));
        cx.run_until_parked();
        assert!(
            model.read_with(cx, |m, _| m.ui().file_drafts.values().next().unwrap().0
                == original)
        );
        view.update(cx, |v, cx| v.save_file(cx));
        cx.run_until_parked();
        assert_eq!(std::fs::read(&path).unwrap(), b"outside");
    }

    #[gpui::test]
    fn review_line_notes_keep_the_side_and_reject_old_menus(cx: &mut TestAppContext) {
        use crate::testing::press;
        use jiji_core::{
            review::{Anchor, NoteState, Side},
            RepoBackend as _,
        };
        let dir = crate::testing::scratch("review-line-note");
        let repo = crate::testing::jj_repo(&dir, "review");
        let root = Path::new(&repo);
        let backend = jiji_core::JjBackend::default();
        let path = "story.txt";
        let original = (1..=34).map(|i| format!("line {i}\n")).collect::<String>();
        std::fs::write(root.join(path), &original).unwrap();
        let base = backend.refresh(root).unwrap().working_copy;
        backend.new_change(root, &base).unwrap();
        let body = original
            .replace("line 7\n", "new line\nmore\n")
            .replace("line 28\n", "late edit\n");
        std::fs::write(root.join(path), &body).unwrap();
        let model = crate::testing::install(&dir, cx);
        model.update(cx, |m, cx| m.plant_repo(backend.refresh(root).unwrap(), cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let view = workbench(window, cx);
        assert!(!menu_for(&model, window, on_line(path, 7), cx).contains(&"diff.lineNote"));
        model.update(cx, |m, cx| m.close_menu(cx));
        press(window.into(), "cmd-shift-r", cx);
        // Extra context, headers and empty halves have no source line to anchor.
        assert!(!menu_for(&model, window, on_line(path, 18), cx).contains(&"diff.lineNote"));
        assert!(!menu_for(&model, window, on_header(path), cx).contains(&"diff.lineNote"));
        let line_note = |point, cx: &mut TestAppContext| {
            assert!(menu_for(&model, window, point, cx).contains(&"diff.lineNote"));
            let action = sections(&model, cx)
                .into_iter()
                .flatten()
                .find(|item| item.id == "diff.lineNote")
                .unwrap()
                .action
                .unwrap();
            model.update(cx, |m, cx| {
                m.close_menu(cx);
                m.run_action(action.clone(), cx);
            });
            cx.run_until_parked();
            action
        };
        let old_menu = line_note(on_line(path, 7), cx);
        press(window.into(), "o l d enter", cx);
        let target = DiffTarget {
            path: Some(path.into()),
            new_no: Some(29),
            ..DiffTarget::default()
        };
        line_note(target, cx);
        press(window.into(), "n e w enter", cx);
        let status =
            |cx: &mut TestAppContext| view.read_with(cx, |v, _| v.review_status().unwrap());
        let saved = status(cx);
        assert_eq!(saved.notes.len(), 2);
        assert_eq!(saved.notes[0].body, "old");
        assert_eq!(
            saved.notes[0].anchor,
            Some(Anchor {
                hunk: 1,
                line: Some((Side::Old, 7))
            })
        );
        assert_eq!(
            saved.notes[1].anchor,
            Some(Anchor {
                hunk: 2,
                line: Some((Side::New, 29))
            })
        );
        // The shortcut picks the first visible changed row without a mouse.
        press(window.into(), "cmd-shift-l k e y enter", cx);
        let noted = status(cx);
        assert_eq!(noted.notes.len(), 3);
        assert!(noted.notes[2].anchor.as_ref().unwrap().line.is_some());
        // A rewrite invalidates only the changed hunk and relocates the other note.
        std::fs::write(root.join(path), body.replace("new line", "changed\nagain")).unwrap();
        model.update(cx, |m, cx| {
            m.apply_snapshot(Arc::new(backend.refresh(root).unwrap()), cx)
        });
        cx.run_until_parked();
        let rewritten = status(cx);
        assert_ne!(rewritten.commit_id, saved.commit_id);
        assert_eq!(rewritten.notes[0].state, NoteState::Stale);
        assert_eq!(rewritten.notes[1].state, NoteState::Moved);
        assert_eq!(
            rewritten.notes[1].anchor.as_ref().unwrap().line,
            Some((Side::New, 30))
        );
        model.update(cx, |m, cx| m.run_action(old_menu, cx));
        cx.run_until_parked();
        press(window.into(), "z enter", cx);
        assert_eq!(status(cx).notes.len(), 3);
    }

    #[gpui::test]
    fn local_review_can_split_an_unloaded_hunk(cx: &mut TestAppContext) {
        use jiji_core::{snapshot::FileDiffContent, RepoBackend as _};
        let dir = crate::testing::scratch("review-split");
        let repo = crate::testing::jj_repo(&dir, "review");
        let root = Path::new(&repo);
        let backend = jiji_core::JjBackend::default();
        let path = "z-last.txt";
        let original = (0..30).map(|i| format!("line {i}\n")).collect::<String>();
        std::fs::write(root.join(path), &original).unwrap();
        let base = backend.refresh(root).unwrap().working_copy;
        backend.new_change(root, &base).unwrap();
        std::fs::write(
            root.join(path),
            original
                .replace("line 5\n", "first edit\n")
                .replace("line 25\n", "second edit\n"),
        )
        .unwrap();
        for n in 0..140 {
            std::fs::write(root.join(format!("f{n}")), "sample").unwrap();
        }
        let snap = backend.refresh(root).unwrap();
        let wc = snap.working_copy.clone();
        let model = crate::testing::install(&dir, cx);
        model.update(cx, |m, cx| m.plant_repo(snap, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let view = workbench(window, cx);
        crate::testing::press(window.into(), "cmd-shift-r", cx);
        let surface = view.read_with(cx, |v, _| v.surface.clone());
        view.read_with(cx, |v, _| {
            let status = v.review_status().expect("review loaded");
            assert_eq!(status.files[140].hunks.len(), 2);
            assert_eq!(status.files[140].path, path);
        });
        surface.update(cx, |_, cx| {
            cx.emit(DiffEvent::Review {
                file: 140,
                hunk: Some(2),
                note: false,
            })
        });
        cx.run_until_parked();
        view.read_with(cx, |v, _| {
            let status = v.review_status().unwrap();
            assert_eq!(status.files[140].hunks[1].owners, ["human"]);
            assert!(matches!(
                v.diff.current().unwrap().files[140].content,
                FileDiffContent::Omitted
            ));
        });
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |v, cx| v.review_split(true, window, cx))
            })
            .unwrap();
        cx.run_until_parked();
        crate::testing::press(window.into(), "cmd-enter", cx);
        let carved = backend.change_diff(root, &wc).unwrap();
        assert_eq!(carved.files.len(), 1);
        assert_eq!(carved.files[0].path, path);
        let hunks = crate::logic::split::file_hunks(&carved.files[0]);
        assert_eq!(hunks.len(), 1);
        assert_eq!(hunks[0].old_start, 23);
    }

    #[gpui::test]
    fn sibling_plans_run_only_after_confirmation_and_undo_in_one_step(cx: &mut TestAppContext) {
        use super::header::{Confirm, Tray};
        let dir = crate::testing::scratch("sibling-plans");
        let model = crate::testing::install(&dir, cx);
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.try_demo(cx));
        cx.run_until_parked();
        let view = workbench(window, cx);
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        let cx = &mut visual;
        let snapshot = model.read_with(cx, |m, _| m.snapshot().cloned().unwrap());
        let id = &snapshot.working_copy;
        let node = crate::logic::inspect::find_node(&snapshot, id).unwrap();
        let parent = &node.parents[0];
        let path = Path::new(&snapshot.repo_path).join("README.md");
        let old_text = std::fs::read(&path).unwrap();
        model.update(cx, |m, cx| {
            m.send_intent(
                crate::app::UiIntent::Split {
                    into: false,
                    pick: Some(crate::logic::split::Preselect {
                        commit_id: node.commit_id.clone(),
                        path: "README.md".into(),
                        part: crate::logic::split::Part::File,
                    }),
                },
                cx,
            )
        });
        cx.run_until_parked();
        let switch = cx.debug_bounds("split-mode").unwrap().center();
        cx.simulate_click(switch, gpui::Modifiers::none());
        cx.run_until_parked();
        assert_eq!(std::fs::read(&path).unwrap(), old_text);
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        assert_ne!(std::fs::read(&path).unwrap(), old_text);
        model.read_with(cx, |m, _| {
            let s = m.snapshot().unwrap();
            assert_ne!(&s.working_copy, id);
            assert_eq!(
                crate::logic::inspect::find_node(s, &s.working_copy)
                    .unwrap()
                    .parents,
                node.parents
            );
        });
        model.update(cx, |m, cx| m.undo_last_mutation(cx));
        cx.run_until_parked();
        assert_eq!(std::fs::read(&path).unwrap(), old_text);
        model.update(cx, |m, cx| {
            m.select_node(Some(id.clone()), cx);
        });
        cx.run_until_parked();
        let graph = view.read_with(cx, |v, _| v.graph_focus.clone());
        window
            .update(cx, |_, window, cx| window.focus(&graph, cx))
            .unwrap();
        cx.simulate_keystrokes("shift-down shift-down shift-up");
        cx.run_until_parked();
        assert_eq!(
            model.read_with(cx, |m, _| m.ui().selected_range.clone()),
            Some(vec![id.clone(), parent.clone()])
        );
        cx.simulate_keystrokes("p");
        cx.run_until_parked();
        assert_eq!(
            view.read_with(cx, |v, _| v.header.tray.clone()),
            Tray::Confirm(Confirm::Parallelize)
        );
        assert!(path.with_file_name("schedule.test.js").exists());
        cx.simulate_keystrokes("cmd-enter");
        cx.run_until_parked();
        assert!(!path.with_file_name("schedule.test.js").exists());
        model.update(cx, |m, cx| m.undo_last_mutation(cx));
        cx.run_until_parked();
        assert!(path.with_file_name("schedule.test.js").exists());
    }

    #[gpui::test]
    fn overview_stack_actions_open_a_plan_and_reject_a_changed_lane(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("overview-lane-actions");
        let model = crate::testing::install(&dir, cx);
        let window = cx.add_window(Shell::new);
        model.update(cx, |m, cx| m.try_demo(cx));
        cx.run_until_parked();
        let view = workbench(window, cx);
        let snapshot = model.read_with(cx, |m, _| m.snapshot().cloned().unwrap());
        let changes = snapshot
            .workstreams
            .iter()
            .find(|w| w.is_active)
            .unwrap()
            .node_ids
            .clone();
        let open = |ids: Vec<String>, rebase, cx: &mut TestAppContext| {
            model.update(cx, |m, cx| {
                m.open_target(
                    &snapshot.repo_path,
                    changes[0].clone(),
                    Some(crate::app::UiIntent::OverviewLane {
                        changes: ids,
                        rebase,
                    }),
                    cx,
                )
            });
            cx.run_until_parked();
        };
        open(changes.clone(), true, cx);
        assert_eq!(
            model.read_with(cx, |m, _| m.ui().selected_range.clone()),
            Some(changes.clone())
        );
        view.read_with(cx, |v, _| {
            assert_eq!(v.header.tray, super::header::Tray::Rebase);
            assert_eq!(
                v.header.parents,
                snapshot
                    .trunk_target
                    .clone()
                    .into_iter()
                    .collect::<Vec<_>>()
            );
        });
        crate::testing::press(window.into(), "escape", cx);
        open(changes.clone(), false, cx);
        view.read_with(cx, |v, _| {
            assert!(matches!(v.header.tray, super::header::Tray::Confirm(_)))
        });
        crate::testing::press(window.into(), "escape", cx);
        open(changes[..2].to_vec(), false, cx);
        model.read_with(cx, |m, _| {
            assert!(m.ui().error.is_some());
            assert_eq!(
                m.snapshot().unwrap().operations[0].id,
                snapshot.operations[0].id
            );
        });
    }

    #[gpui::test]
    fn the_demo_can_split_and_undo_without_clicking_the_graph(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("demo-shortcut");
        let model = crate::testing::install(&dir, cx);
        let window = cx.add_window(Shell::new);
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        {
            let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
            let button = visual.debug_bounds("open-demo").unwrap();
            visual.simulate_click(button.center(), gpui::Modifiers::none());
            visual.run_until_parked();
        }
        let view = workbench(window, cx);
        assert!(window
            .update(cx, |_, window, cx| view
                .read(cx)
                .graph_focus
                .is_focused(window))
            .unwrap());
        crate::testing::press(window.into(), "x", cx);
        let original = view.update(cx, |view, cx| {
            assert_eq!(view.header.tray, super::header::Tray::Split);
            let diff = view.diff.current().unwrap();
            let index = diff
                .files
                .iter()
                .position(|f| f.path == "schedule.js")
                .unwrap();
            view.pick_part(index, crate::logic::split::Part::Hunk(1), cx);
            view.snapshot.working_copy.clone()
        });
        crate::testing::press(window.into(), "cmd-enter", cx);
        view.read_with(cx, |view, _| {
            assert_ne!(view.snapshot.working_copy, original);
            let files = &view.diff.current().unwrap().files;
            assert_eq!(files.len(), 1);
            assert_eq!(files[0].path, "schedule.js");
            assert_eq!(crate::logic::split::file_hunks(&files[0]).len(), 1);
        });
        crate::testing::press(window.into(), "cmd-z", cx);
        model.read_with(cx, |m, _| {
            assert!(m.ui().error.is_none());
            assert_eq!(m.snapshot().unwrap().working_copy, original);
        });
    }

    #[gpui::test]
    fn a_split_selection_belongs_to_the_reviewed_version(cx: &mut TestAppContext) {
        use jiji_core::RepoBackend as _;

        let dir = crate::testing::scratch("split-after-save");
        let repo = crate::testing::jj_repo(&dir, "repo");
        let root = Path::new(&repo);
        std::fs::write(root.join("picked.txt"), "reviewed\n").unwrap();
        std::fs::write(root.join("other.txt"), "keep here\n").unwrap();
        let backend = jiji_core::JjBackend::default();
        let shown = backend.refresh(root).unwrap();
        let working_copy = shown.working_copy.clone();
        let commit_id = crate::logic::inspect::find_node(&shown, &working_copy)
            .unwrap()
            .commit_id
            .clone();
        let model = crate::testing::install(&dir, cx);
        model.update(cx, |model, cx| model.plant_repo(shown, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        model.update(cx, |model, cx| {
            model.send_intent(
                crate::app::UiIntent::Split {
                    into: false,
                    pick: Some(crate::logic::split::Preselect {
                        commit_id,
                        path: "picked.txt".into(),
                        part: crate::logic::split::Part::File,
                    }),
                },
                cx,
            )
        });
        cx.run_until_parked();
        let view = workbench(window, cx);
        assert!(view.read_with(cx, |view, _| view.header.split.contains_key("picked.txt")));

        std::fs::write(root.join("picked.txt"), "saved after selecting\n").unwrap();
        crate::testing::press(window.into(), "cmd-enter", cx);
        let updated = backend.refresh(root).unwrap();
        assert_eq!(
            updated.working_copy, working_copy,
            "the split ran on a newer edit"
        );
        model.update(cx, |model, cx| model.apply_snapshot(Arc::new(updated), cx));
        cx.run_until_parked();
        view.read_with(cx, |view, _| {
            assert_eq!(view.header.tray, super::header::Tray::Split);
            assert!(view.header.split.is_empty());
        });
    }

    #[gpui::test]
    fn a_split_is_made_from_the_keyboard_alone(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("keyboard-split", cx);
        let keys = window.into();
        let view = workbench(window, cx);
        let focused = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| window.focused(cx))
                .unwrap()
        };
        // Through the files and the divider, then the working copy's verbs —
        // Describe, New, Split. Space opens the tray.
        let graph = view.read_with(cx, |view, _| view.graph_focus.clone());
        window
            .update(cx, |_, window, cx| window.focus(&graph, cx))
            .unwrap();
        tab_to(window, |v| v.diff.tree_focus.clone(), cx);
        tab_to(window, |v| v.divider_focus.clone(), cx);
        crate::testing::press(keys, "tab tab tab", cx);
        let split = focused(cx);
        crate::testing::press(keys, "space", cx);
        view.read_with(cx, |view, _| {
            assert_eq!(view.header.tray, super::header::Tray::Split);
            assert!(!view.header.more.is_open());
        });
        // Tab past the tray and optional file tree to the diff. Its first
        // tab stop is the first visible file's checkbox.
        use gpui::Focusable as _;
        let diff = view.read_with(cx, |v, cx| v.surface.focus_handle(cx));
        for _ in 0..15 {
            if focused(cx).as_ref() == Some(&diff) {
                break;
            }
            crate::testing::press(keys, "tab", cx);
        }
        assert_eq!(focused(cx), Some(diff));
        crate::testing::press(keys, "tab space", cx);
        view.read_with(cx, |view, _| {
            assert!(view.header.split.contains_key(VIEWPORT), "nothing checked");
        });
        // Confirm with focus still on the file.
        crate::testing::press(keys, "cmd-enter", cx);
        let done = model.read_with(cx, |model, _| model.ui().last_mutation.clone());
        assert!(done.is_some(), "the split did not run");
        // The tray closes, and the keys are back on Split.
        assert_eq!(
            view.read_with(cx, |view, _| view.header.tray.clone()),
            super::header::Tray::None
        );
        assert_eq!(focused(cx), split);
    }

    #[gpui::test]
    fn the_dividers_move_from_the_keyboard_and_keep_independent_sizes(cx: &mut TestAppContext) {
        let (dir, model, window) = mock_workbench("keyboard-dividers", cx);
        let keys = window.into();
        let view = workbench(window, cx);
        let widths = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, _| (view.shown_width(), view.diff.tree_width))
        };
        let (graph, tree) = widths(cx);
        let (min, max) = view.read_with(cx, |view, _| view.graph_limits());

        let height = |cx: &mut TestAppContext| {
            view.read_with(cx, |v, _| {
                f32::from(
                    v.diff
                        .tree_scroll
                        .0
                        .borrow()
                        .base_handle
                        .bounds()
                        .size
                        .height,
                )
            })
        };
        let initial = height(cx);
        tab_to(window, |view| view.diff.tree_divider.clone(), cx);
        crate::testing::press(keys, "up up down", cx);
        assert_eq!(height(cx), initial + 16.);
        assert_eq!(widths(cx).1, tree);
        let kept = |key: &str| crate::store::Store::at(dir.join("data")).pref::<f32>(key);
        assert_eq!(
            kept("pane.files_height"),
            Some(initial + 16. + crate::diff::model::HEADER_H)
        );

        tab_to(window, |view| view.divider_focus.clone(), cx);
        crate::testing::press(keys, "right", cx);
        assert_eq!(widths(cx).0, graph + 16.);
        crate::testing::press(keys, "left left", cx);
        assert_eq!(widths(cx).0, graph - 16.);
        crate::testing::press(keys, "home", cx);
        assert_eq!(widths(cx).0, min);
        crate::testing::press(keys, "end", cx);
        assert_eq!(widths(cx).0, max);
        crate::testing::press(keys, "left", cx);

        view.update(cx, |v, cx| v.dock_tree(true, cx));
        cx.run_until_parked();
        tab_to(window, |view| view.diff.tree_divider.clone(), cx);
        crate::testing::press(keys, "right right", cx);
        assert_eq!(widths(cx).1, tree + 32.);
        crate::testing::press(keys, "home", cx);
        assert_eq!(widths(cx).1, super::diffpane::TREE_MIN);
        crate::testing::press(keys, "end left", cx);
        assert_eq!(widths(cx).1, super::diffpane::TREE_MAX - 16.);

        // Both are kept as they moved, and a relaunch reads them back.
        assert_eq!(kept("pane.graph"), Some(max - 16.));
        assert_eq!(kept("pane.filetree"), Some(super::diffpane::TREE_MAX - 16.));
        view.update(cx, |v, cx| v.dock_tree(false, cx));
        cx.run_until_parked();
        assert_eq!(height(cx), initial + 16.);
        drop(model);
    }

    #[gpui::test]
    fn a_narrow_window_takes_room_from_the_graph_but_never_its_kept_width(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("narrow-graph");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        model.update(cx, |model, _| model.store.set_pref("pane.graph", &700f32));
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        let shown = |vcx: &mut gpui::VisualTestContext, width: f32| {
            vcx.simulate_resize(gpui::size(px(width), px(800.)));
            vcx.run_until_parked();
            let view = workbench(window, vcx);
            view.read_with(vcx, |view, _| (view.shown_width(), view.graph_limits().1))
        };
        // Too narrow for 700 beside the diff's minimum: the graph gives way.
        let (narrow, limit) = shown(&mut vcx, 900.);
        assert!(narrow < 700. && narrow == limit, "{narrow} {limit}");
        let kept = || crate::store::Store::at(dir.join("data")).pref::<f32>("pane.graph");
        assert_eq!(kept(), Some(700.));
        // Room again: the kept width comes back.
        assert_eq!(shown(&mut vcx, 1600.).0, 700.);
        drop(model);
    }

    #[gpui::test]
    fn typing_in_a_field_types_and_tab_leaves_it(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("keyboard-typing", cx);
        let keys = window.into();
        let view = workbench(window, cx);
        let graph = view.read_with(cx, |view, _| view.graph_focus.clone());
        window
            .update(cx, |_, window, cx| window.focus(&graph, cx))
            .unwrap();
        crate::testing::press(keys, "a", cx);
        use super::header::{Confirm, Tray};
        view.read_with(cx, |v, _| {
            assert_eq!(v.header.tray, Tray::Confirm(Confirm::Abandon))
        });
        assert!(model.read_with(cx, |m, _| m.ui().last_mutation.is_none()));
        crate::testing::press(keys, "escape d", cx);
        let selected = |cx: &mut TestAppContext| {
            model.read_with(cx, |model, _| model.ui().selected_node.clone())
        };
        let before = selected(cx);
        // The workbench's bare keys, Space and the arrows are text here.
        crate::testing::press(keys, "j k g w a n x space left right", cx);
        cx.simulate_input(keys, "@");
        let (text, mode, editing) = view.read_with(cx, |view, cx| {
            (
                view.header.editor.read(cx).text().to_owned(),
                view.mode,
                view.header.tray.clone(),
            )
        });
        assert_eq!(text, "jkgwanx @");
        assert_eq!(mode, crate::app::WorkbenchMode::Graph);
        assert_eq!(editing, super::header::Tray::Edit);
        assert_eq!(selected(cx), before);
        // Tab moves on, as from any field: the editor keeps its text.
        crate::testing::press(keys, "tab", cx);
        let still_in = window
            .update(cx, |_, window, cx| {
                view.read(cx).header.editor.read(cx).is_focused(window)
            })
            .unwrap();
        assert!(!still_in);
    }

    #[gpui::test]
    fn cmd_z_is_a_fields_own_undo_and_jj_undo_everywhere_else(cx: &mut TestAppContext) {
        let (_dir, model, window) = mock_workbench("undo-keys", cx);
        let keys = window.into();
        // Keys land in the key window, which the shell checks for.
        window
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        let error =
            |cx: &mut TestAppContext| model.read_with(cx, |model, _| model.ui().error.clone());
        // Out of a field the keys reach `jj undo` and `jj redo`, which the
        // mock refuses: its refusal is how this test sees them arrive.
        for (key, verb) in [("cmd-z", "undo"), ("cmd-shift-z", "redo")] {
            crate::testing::press(keys, key, cx);
            assert!(
                error(cx).is_some_and(|error| error.message.contains(verb)),
                "{key}"
            );
            model.update(cx, |model, cx| model.dismiss_error(cx));
        }
        // In a field they take typing back and forth, and nothing further
        // when its own history runs out.
        let view = workbench(window, cx);
        window
            .update(cx, |_, window, cx| {
                view.update(cx, |view, cx| view.open_editor(window, cx))
            })
            .unwrap();
        let text = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, cx| view.header.editor.read(cx).text().to_owned())
        };
        let before = text(cx);
        cx.simulate_input(keys, "x");
        crate::testing::press(keys, "cmd-z cmd-z", cx);
        assert_eq!(text(cx), before);
        crate::testing::press(keys, "cmd-shift-z cmd-shift-z", cx);
        assert_eq!(text(cx), format!("{before}x"));
        assert_eq!(error(cx), None);
    }

    /// The mock repository behind trunk, with a merge of `first` and
    /// `other` just made from the tray. The selection is on the merge, as
    /// after any Create. Answers the merge's id. Only a merge with trunk
    /// takes the first parent's bookmark with it.
    fn merged(
        name: &str,
        first: &'static str,
        other: &str,
        cx: &mut TestAppContext,
    ) -> (super::header::testing::Planted, String) {
        use super::header::testing::{planted_behind, retype, send};

        let planted = planted_behind(name, first, cx);
        let (_, model, window) = &planted;
        send(model, crate::app::UiIntent::Merge, cx);
        // The filter's top match is the other parent, and Return creates.
        retype(*window, other, cx);
        crate::testing::press((*window).into(), "enter", cx);
        let merge = model.read_with(cx, |model, _| {
            let crumb = model.ui().last_mutation.as_ref().expect("a merge was made");
            crumb.outcome.target_change.clone().unwrap()
        });
        (planted, merge)
    }

    #[gpui::test]
    fn a_clean_working_copy_is_distinct_from_the_merge_below_it(cx: &mut TestAppContext) {
        let ((_dir, model, window), _) = merged("clean-copy", "lwnouzpy", "toznkvpq", cx);
        let mut cx = gpui::VisualTestContext::from_window(window.into(), cx);
        assert!(cx.debug_bounds("clean-working-copy").is_none());
        model.update(&mut cx, |m, cx| {
            let working_copy = m.snapshot().unwrap().working_copy.clone();
            m.select_node(Some(working_copy), cx);
        });
        cx.run_until_parked();
        assert!(cx.debug_bounds("clean-working-copy").is_some());
        assert!(cx.debug_bounds("clean-merge").is_none());
        assert!(cx.debug_bounds("files-button").is_none());
    }

    /// A clean merge's own diff is empty, which reads as nothing having
    /// happened. The pane says what it is, and what the merge brought in
    /// is one press away: its diff against the first parent.
    #[gpui::test]
    fn a_clean_merge_says_so_and_compares_with_its_first_parent(cx: &mut TestAppContext) {
        let ((_dir, model, window), merge) = merged("clean-merge", "lwnouzpy", "toznkvpq", cx);
        let view = workbench(window, cx);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        let selected = model.read_with(&vcx, |model, _| model.ui().selected_node.clone());
        assert_eq!(selected.as_deref(), Some(merge.as_str()));

        assert!(vcx.debug_bounds("clean-merge").is_some());
        // It is tagged for what it is, in the header and on its row, where
        // the empty change on top of it is tagged empty.
        assert!(vcx.debug_bounds("fact-merge").is_some());
        assert!(vcx.debug_bounds("fact-empty").is_none());
        let row = |tag: &str, id: &str| -> &'static str {
            Box::leak(format!("row-{tag}-{id}").into_boxed_str())
        };
        let working_copy = model.read_with(&vcx, |model, _| {
            model.snapshot().unwrap().working_copy.clone()
        });
        assert!(vcx.debug_bounds(row("merge", &merge)).is_some());
        assert!(vcx.debug_bounds(row("empty", &merge)).is_none());
        assert!(vcx.debug_bounds(row("empty", &working_copy)).is_some());

        let compare = vcx
            .debug_bounds("clean-merge-compare")
            .expect("the comparison is offered");
        vcx.simulate_click(compare.center(), gpui::Modifiers::none());
        view.read_with(&vcx, |view, _| {
            assert_eq!(view.compare, CompareMode::Change("lwnouzpy".into()));
        });
        // What is on screen now is that comparison, not the merge's own
        // diff: nothing calls it a clean merge.
        assert!(vcx.debug_bounds("clean-merge").is_none());
    }

    /// With a parent out of the view, the first parent drawn may be the
    /// merge's second: the comparison would show the wrong side, and is
    /// not offered.
    #[gpui::test]
    fn a_clean_merge_with_a_parent_out_of_view_offers_no_comparison(cx: &mut TestAppContext) {
        use jiji_core::mock::MOCK_TRUNK_AHEAD as TRUNK;

        let ((_dir, model, window), merge) = merged("merge-parent-hidden", "lwnouzpy", TRUNK, cx);
        let mut vcx = gpui::VisualTestContext::from_window(window.into(), cx);
        assert!(vcx.debug_bounds("clean-merge-compare").is_some());
        let mut narrowed = model.read_with(&vcx, |model, _| (**model.snapshot().unwrap()).clone());
        let node = narrowed
            .nodes
            .iter_mut()
            .find(|node| node.id == merge)
            .unwrap();
        // Three parents, the first of them not drawn.
        node.parent_count = 3;
        model.update(&mut vcx, |model, cx| model.apply_snapshot(Arc::new(narrowed), cx));
        vcx.run_until_parked();
        assert!(vcx.debug_bounds("clean-merge").is_some());
        assert!(vcx.debug_bounds("clean-merge-compare").is_none());
    }
}
