//! The diff surface: one custom-painted GPUI element.
//!
//! Nothing here is a tree of per-row elements. The element owns the whole
//! viewport and paints it directly each frame: find the visible rows with a
//! binary search over the layout's prefix sums, fill their backgrounds,
//! shape and paint their text, then overlay the pinned file header and the
//! scroll thumbs. Scrolling, hit-testing, selection and copy all run
//! against the same row model, so there is no DOM to mount or unmount and
//! nothing for a scroll-anchoring heuristic to fight.

use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{
    actions, fill, font, point, prelude::*, px, quad, relative, AnyTooltip, AnyView, App,
    BorderStyle, Bounds, ClipboardItem, ContentMask, Context, CursorStyle, DispatchPhase,
    ElementId, Entity, EventEmitter, FocusHandle, Focusable, Font, FontStyle, FontWeight,
    GlobalElementId, Hitbox, HitboxBehavior, Hsla, InspectorElementId, KeyBinding, LayoutId,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, Point, ScrollEvent,
    ShapedLine, SharedString, StrikethroughStyle, Style, Task, TextAlign, TextRun,
    TransformationMatrix, Window,
};
use jiji_core::snapshot::{ChangeDiff, FileStatus, RegionChoice};

mod controls;
mod find;
use find::Matches;
mod moves;
mod notes;
mod ruler;
mod search;
mod shaping;
use controls::Controls;
use ruler::Ruler;
use shaping::Shapes;

use crate::diff::highlight::Syn;
use crate::diff::model::{
    Cell, DiffDoc, Expansion, FileModel, Kind, Layout, LineId, Prepared, Row, Wraps, CODE_SIZE,
    GAP_H, HEADER_H, IMAGE_MAX_H, NOTE_H, REGION_H, SIDE_H,
};
use crate::diff::picture::{frame_at, Pictures};
use crate::logic::split::{self, Part};
use crate::logic::text::file_title;
use crate::theme::{theme, Theme};
use crate::ui::input::{Copy, SelectAll};
use crate::ui::{shape_label as label, AxisLock, IconName};

actions!(
    diff,
    [
        PageDown,
        PageUp,
        ScrollTop,
        ScrollBottom,
        NextFile,
        PrevFile,
        NextHunk,
        FollowMove,
        PrevHunk,
    ]
);

/// Keys that belong to the diff while it has focus. Copy and Select All
/// are the text fields' own actions, so Edit ▸ Copy and Edit ▸ Select All
/// in the menu bar reach a focused diff as they reach a field.
pub fn bind_keys(cx: &mut App) {
    let diff = Some("DiffSurface");
    use crate::shortcuts::NativeBindings as _;
    cx.bind_shortcuts([
        KeyBinding::new("cmd-c", Copy, diff),
        KeyBinding::new("cmd-a", SelectAll, diff),
        KeyBinding::new("space", PageDown, diff),
        KeyBinding::new("pagedown", PageDown, diff),
        KeyBinding::new("shift-space", PageUp, diff),
        KeyBinding::new("pageup", PageUp, diff),
        KeyBinding::new("cmd-up", ScrollTop, diff),
        KeyBinding::new("home", ScrollTop, diff),
        KeyBinding::new("cmd-down", ScrollBottom, diff),
        KeyBinding::new("end", ScrollBottom, diff),
        crate::shortcuts::binding(cx, "]", NextFile, diff),
        crate::shortcuts::binding(cx, "[", PrevFile, diff),
        crate::shortcuts::binding(cx, "alt-]", NextHunk, diff),
        crate::shortcuts::binding(cx, "alt-m", FollowMove, diff),
        crate::shortcuts::binding(cx, "alt-[", PrevHunk, diff),
    ]);
}

const XS: f32 = 11.;
const SMALL: f32 = 12.;
/// Left padding inside a code cell, and the breathing room kept after the
/// widest line at full pan.
const CODE_PAD_L: f32 = 8.;
const CODE_PAD_R: f32 = 16.;
/// Width of the strip at the right edge that belongs to the scroll thumb.
const THUMB_ZONE: f32 = 12.;
/// Depth of the band along a file's bottom edge where its sideways thumb
/// takes the pointer.
const THUMB_BAND: f32 = 12.;
const MIN_THUMB: f32 = 28.;
/// How far inside a code column's edges a selection drag starts pulling
/// the lines along: the belt WebKit keeps.
const PULL_BELT: f32 = 20.;
/// Pull speed per point of overshoot, and its ceiling, per second.
const PULL_RATE: f32 = 21.;
const PULL_MAX: f32 = 2880.;

/// What sits under a right-click, for the context menu.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DiffTarget {
    /// The file under the pointer, as an index into the diff's files.
    pub file: Option<usize>,
    pub path: Option<String>,
    /// The pointer is on a file header rather than a line.
    pub on_header: bool,
    pub old_no: Option<u32>,
    pub new_no: Option<u32>,
    /// The line's own text, without the gutter.
    pub line_text: Option<String>,
    /// The current text selection, when there is one.
    pub selection: Option<String>,
}

impl DiffTarget {
    /// The line under the pointer, by its old and new numbers; `None` on a
    /// header or between lines.
    pub fn line(&self) -> Option<(Option<u32>, Option<u32>)> {
        (!self.on_header && (self.old_no.is_some() || self.new_no.is_some()))
            .then_some((self.old_no, self.new_no))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum DiffEvent {
    /// The file under the reading line (the surface's top edge) changed.
    ActiveFile(usize),
    FindProgress,
    OpenNote(u64),
    Review {
        file: usize,
        hunk: Option<usize>,
        note: bool,
    },
    Pick(usize, Part),
    ConfirmSplit,
    Context {
        position: Point<Pixels>,
        target: DiffTarget,
    },
    /// A conflicted file's Resolve button was pressed.
    Resolve(usize, Vec<Option<RegionChoice>>),
}

/// The Resolve affordance on conflicted file headers.
#[derive(Clone, Debug, PartialEq)]
pub struct ResolveOffer {
    /// The blocking three-way editor writes a complete result on Accept.
    pub external: bool,
    /// The merge tool's display name.
    pub tool: Option<SharedString>,
    /// The file currently handed to the tool, by path.
    pub waiting: Option<String>,
    /// Another conflict is with the tool; this one cannot start.
    pub disabled: bool,
}

/// One occurrence of the find query: a file's path (its header), or a
/// stretch of one line.
#[derive(Clone, Debug, PartialEq)]
pub struct FindMatch {
    pub file: usize,
    pub line: Option<(LineId, Range<u32>)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Side {
    Left,
    Right,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct Pos {
    row: usize,
    col: usize,
}

/// A text selection. In the split layout it lives on one side, like
/// selecting in one pane of a side-by-side tool: dragging never drags the
/// other side's text into the clipboard.
#[derive(Clone, Copy, Debug)]
struct Selection {
    anchor: Pos,
    head: Pos,
    side: Side,
}

impl Selection {
    fn ordered(&self) -> (Pos, Pos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Drag {
    None,
    Select,
    /// Dragging the vertical thumb; the offset is where on the thumb it was
    /// grabbed.
    Thumb(f32),
    /// Dragging a file's sideways thumb.
    Pan(PanGrab),
}

/// A hold on a sideways thumb: whose it is, the track it runs on, and
/// where on the thumb it was grabbed.
#[derive(Clone, Copy, PartialEq)]
struct PanGrab {
    file: usize,
    track: (f32, f32),
    grab: f32,
}

/// A file's sideways scroll bar: one thumb per code column, all riding
/// the file's one offset.
#[derive(Clone, Copy)]
struct PanBar {
    file: usize,
    /// The edge the thumbs rest on: the viewport's bottom while the file
    /// passes, the file's own end when that comes first.
    seat: f32,
    pan: f32,
    max_pan: f32,
    /// Each code column's left and right edge.
    tracks: [(f32, f32); 2],
    columns: usize,
}

impl PanBar {
    fn tracks(&self) -> &[(f32, f32)] {
        &self.tracks[..self.columns]
    }

    /// A column's thumb: its left edge and width.
    fn thumb(&self, (x0, x1): (f32, f32)) -> (f32, f32) {
        let span = x1 - x0;
        let width = (span * span / (span + self.max_pan))
            .max(MIN_THUMB)
            .min(span);
        (x0 + self.pan / self.max_pan * (span - width), width)
    }

    /// The offset that puts a column's thumb with its left edge at `left`.
    fn pan_at(&self, track: (f32, f32), left: f32) -> f32 {
        let (_, width) = self.thumb(track);
        let travel = (track.1 - track.0 - width).max(1.);
        (left - track.0) / travel * self.max_pan
    }

    /// The thumb under a point, held where the point is.
    fn grab(&self, x: f32, y: f32) -> Option<PanGrab> {
        if y < self.seat - THUMB_BAND || y > self.seat {
            return None;
        }
        self.tracks().iter().find_map(|&track| {
            let (left, width) = self.thumb(track);
            (x >= left && x <= left + width).then_some(PanGrab {
                file: self.file,
                track,
                grab: x - left,
            })
        })
    }
}

/// A tooltip in waiting over a file header. Once the pointer has rested
/// there a tooltip's delay, a header that could not show its path whole
/// names it.
struct HeaderTip {
    file: usize,
    due: bool,
    /// The tooltip, and where the pointer was when it went up: where it
    /// stays.
    shown: Option<(AnyView, Point<Pixels>)>,
    _wait: Task<()>,
}

/// Which code column a paint pass covers.
#[derive(Clone, Copy, PartialEq)]
enum Column {
    /// Unified lines, one-sided files and conflict content.
    Full,
    Left,
    Right,
}

struct Metrics {
    /// Crossfade frames share a palette ID, but each has its own colors.
    theme: Rc<Theme>,
    code: Font,
    size: f32,
    ui: Font,
    /// Advance of one column at the code size and at the gutter size.
    ch: f32,
    ch_xs: f32,
    system: Rc<gpui::WindowTextSystem>,
    advances: HashMap<Box<str>, f32>,
    plus: ShapedLine,
    minus: ShapedLine,
}

/// Where things sit this frame, in window coordinates.
#[derive(Clone, Copy)]
struct Geo {
    left: f32,
    right: f32,
    top: f32,
    bottom: f32,
    numw: f32,
    signw: f32,
    /// Left edge of the code cell in a full-width row.
    full_code: f32,
    /// The split divider, and each pane's code cell.
    mid: f32,
    left_code: f32,
    right_code: f32,
}

impl Geo {
    fn height(&self) -> f32 {
        self.bottom - self.top
    }
}

fn rect(x0: f32, y0: f32, x1: f32, y1: f32) -> Bounds<Pixels> {
    Bounds::from_corners(point(px(x0), px(y0)), point(px(x1), px(y1)))
}

/// A position across a change of layout. A gap or an image has no
/// source line, so fall back to the same fraction of the file.
struct ReadingAnchor {
    path: SharedString,
    line: Option<Cell>,
    offset: f32,
    depth: f32,
}

pub struct DiffSurface {
    doc: Arc<DiffDoc>,
    source: Option<Arc<ChangeDiff>>,
    page: Option<super::page::Page>,
    expansion: Expansion,
    picks: Option<Rc<split::Selection>>,
    review: Option<Rc<jiji_core::review::Status>>,
    markers: notes::Markers,
    requested_anchor: Option<(usize, jiji_core::review::Anchor)>,
    movement: moves::Navigation,
    query: String,
    /// Non-default layout for folding, inline controls, wrapping or zoom.
    folded: Option<Layout>,
    pub wrap: bool,
    pub font_size: u8,
    wrap_widths: Option<(f32, f32)>,
    collapsed: Vec<bool>,
    focus: FocusHandle,
    split: bool,
    scroll_y: f32,
    /// Horizontal offset per file: long lines pan sideways within their
    /// own file, so one wide file never leaves the others scrolled blank.
    /// With no explicit offset a single giant replacement opens at the edit.
    pan: Vec<Option<f32>>,
    selection: Option<Selection>,
    drag: Drag,
    thumb_hover: bool,
    ruler: Option<Ruler>,
    header_hover: Option<usize>,
    tip: Option<HeaderTip>,
    /// The file under the pointer: the one whose sideways thumb shows.
    pointer_file: Option<usize>,
    /// The pointer is on that thumb.
    pan_hover: bool,
    wheel: AxisLock,
    /// When a selection drag last pulled the view along, for its pace.
    pulled_at: Option<Instant>,
    metrics: Option<Metrics>,
    geo: Option<Geo>,
    /// Shaped code lines near the viewport, kept across frames so a steady
    /// frame shapes nothing.
    shaped: Shapes,
    numbers: HashMap<(u32, u8), Box<ShapedLine>>,
    search: search::Search,
    find: Matches,
    find_current: usize,
    resolve: Option<ResolveOffer>,
    choices: HashMap<SharedString, Vec<Option<RegionChoice>>>,
    region: Option<(usize, usize)>,
    active_file: usize,
    /// Logical destination of a jump, before clamping to the last page.
    /// Multiple file headers and hunks can share the same scroll offset.
    reading_y: Option<f32>,
    /// Dim the content: what is shown is being replaced.
    stale: bool,
    /// When this diff went on screen: where its animations' loops start.
    shown_at: Instant,
    pictures: Pictures,
    /// The wake for the next frame of an animated picture on screen.
    animating: Option<Task<()>>,
}

impl Focusable for DiffSurface {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<DiffEvent> for DiffSurface {}

impl DiffSurface {
    pub fn new(split: bool, cx: &mut Context<Self>) -> Self {
        cx.on_release(|surface, cx| surface.pictures.clear(cx))
            .detach();
        Self {
            doc: Arc::new(DiffDoc::empty()),
            source: None,
            page: None,
            expansion: Expansion::new(),
            picks: None,
            review: None,
            markers: notes::Markers::default(),
            requested_anchor: None,
            movement: moves::Navigation::default(),
            query: String::new(),
            folded: None,
            wrap: false,
            font_size: CODE_SIZE,
            wrap_widths: None,
            collapsed: Vec::new(),
            // A stop of its own: Space, the page keys and ⌘C read it.
            focus: cx.focus_handle().tab_stop(true),
            split,
            scroll_y: 0.,
            pan: Vec::new(),
            selection: None,
            drag: Drag::None,
            thumb_hover: false,
            ruler: None,
            header_hover: None,
            tip: None,
            pointer_file: None,
            pan_hover: false,
            wheel: AxisLock::default(),
            pulled_at: None,
            metrics: None,
            geo: None,
            shaped: Shapes::default(),
            numbers: HashMap::new(),
            search: search::Search::default(),
            find: Matches::default(),
            find_current: 0,
            resolve: None,
            choices: HashMap::new(),
            region: None,
            active_file: 0,
            reading_y: None,
            stale: false,
            shown_at: Instant::now(),
            pictures: Pictures::default(),
            animating: None,
        }
    }

    /// Put another diff on the surface. `keep_position` is for a refetch
    /// of the same comparison (an auto-refresh): the reader stays where
    /// they were, with the same files collapsed.
    pub fn set_doc(&mut self, prepared: &Prepared, keep_position: bool, cx: &mut Context<Self>) {
        self.source = Some(prepared.diff().clone());
        self.page = prepared.page().cloned();
        self.expansion.clear();
        self.query.clear();
        self.requested_anchor = None;
        self.review = None;
        self.markers = notes::Markers::default();
        self.search = search::Search::default();
        self.movement = moves::Navigation::default();
        self.install_doc(prepared, keep_position, cx);
        if self.page.is_none() {
            self.index_local_moves(cx);
        }
    }

    pub fn expansion(&self) -> &Expansion {
        &self.expansion
    }

    /// More of the same comparison arrived. Reuse the reading anchor and
    /// current search instead of jumping back to the start of the change.
    pub fn install_page(&mut self, prepared: &Prepared, cx: &mut Context<Self>) {
        let changed = self
            .page
            .as_ref()
            .zip(prepared.page())
            .is_some_and(|(a, b)| !Arc::ptr_eq(&a.reader, &b.reader) || a.expanded != b.expanded);
        if changed {
            self.search = search::Search::default();
        }
        self.source = Some(prepared.diff().clone());
        self.page = prepared.page().cloned();
        self.install_doc(prepared, true, cx);
        if changed {
            self.search_other_pages(cx);
        }
    }

    fn install_doc(&mut self, prepared: &Prepared, keep_position: bool, cx: &mut Context<Self>) {
        let doc = prepared.doc().clone();
        // Highlighting runs in batches off the main thread. A diff
        // shown before brings its colours with it.
        for file in prepared.highlighting(cx.background_executor()) {
            if file.peek().is_some() {
                continue;
            }
            let (file, colored) = (file.clone(), doc.clone());
            cx.spawn(async move |this, cx| {
                file.await;
                let _ = this.update(cx, |this, cx| {
                    if Arc::ptr_eq(&this.doc, &colored) {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let files = doc.files.len();
        if keep_position {
            // Same comparison: keep which files are folded and how far
            // each is panned, by path.
            let kept: HashMap<&str, (bool, Option<f32>)> = self
                .doc
                .files
                .iter()
                .zip(self.collapsed.iter().zip(&self.pan))
                .map(|(file, (collapsed, pan))| (file.path.as_ref(), (*collapsed, *pan)))
                .collect();
            (self.collapsed, self.pan) = doc
                .files
                .iter()
                .map(|file| kept.get(file.path.as_ref()).copied().unwrap_or_default())
                .unzip();
        } else {
            self.collapsed = vec![false; files];
            self.pan = vec![None; files];
            self.scroll_y = 0.;
            self.reading_y = None;
            self.active_file = 0;
            self.shown_at = Instant::now();
        }
        self.region = None;
        self.choices.retain(|path, picks| {
            let old = self.doc.files.iter().find(|f| f.path == *path);
            let new = doc.files.iter().find(|f| f.path == *path);
            keep_position
                && old.zip(new).is_some_and(|(a, b)| {
                    a.revision == b.revision && b.regions as usize == picks.len()
                })
        });
        self.shaped.switch(&self.doc, &doc);
        self.relayout(cx, |s| s.doc = doc);
        self.tip = None;
        self.refreshed_matches(cx);
        if let Some((file, anchor)) = self.requested_anchor.take() {
            self.scroll_to_anchor(file, anchor, cx);
        }
        if let Some(target) = self.movement.pending.take() {
            self.reveal_move(target, cx);
        }
        cx.notify();
    }

    pub fn tree_index(&self, include: Option<&dyn Fn(usize) -> bool>) -> super::model::TreeIndex {
        self.doc.tree_index(include)
    }

    pub fn files(&self) -> &[FileModel] {
        &self.doc.files
    }

    pub fn set_stale(&mut self, stale: bool, cx: &mut Context<Self>) {
        if self.stale != stale {
            self.stale = stale;
            if stale {
                self.search = search::Search::default();
                self.find_current = 0;
            }
            cx.notify();
        }
    }

    pub fn region_choices(&self, file: usize) -> &[Option<RegionChoice>] {
        self.doc
            .files
            .get(file)
            .and_then(|model| self.choices.get(&model.path))
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub fn set_resolve(&mut self, offer: Option<ResolveOffer>, cx: &mut Context<Self>) {
        if self.resolve != offer {
            self.resolve = offer;
            cx.notify();
        }
    }

    fn base_layout(&self) -> &Layout {
        if self.split {
            &self.doc.split
        } else {
            &self.doc.unified
        }
    }

    fn display_layout(&self) -> Layout {
        self.base_layout().displayed(
            &self.collapsed,
            (self.picks.is_some() || self.review.is_some()).then_some(self.doc.files.as_slice()),
            self.review.is_some() && self.picks.is_none(),
            self.font_size,
        )
    }

    fn anchor(&self, y: f32) -> Option<ReadingAnchor> {
        let layout = self.layout();
        let row = layout.row_at(y);
        let line = layout.rows.get(row)?.cells().find(|cell| cell.no != 0);
        let file = layout.file_of(row);
        let start = layout.file_top(file);
        let span = (layout.file_bottom(file) - start).max(1.);
        Some(ReadingAnchor {
            path: self.doc.files[file].path.clone(),
            line,
            offset: y - layout.tops[row],
            depth: ((y - start) / span).clamp(0., 1.),
        })
    }

    fn locate(&self, anchor: ReadingAnchor) -> Option<f32> {
        let file = self.doc.files.iter().position(|f| f.path == anchor.path)?;
        let layout = self.layout();
        if let Some(line) = anchor.line {
            if let Some(row) = layout.find_cell(file, |c| c.kind == line.kind && c.no == line.no) {
                return Some(layout.offset_in_row(row, anchor.offset));
            }
        }
        let start = layout.file_top(file);
        let end = layout.file_bottom(file);
        Some((start + (end - start) * anchor.depth).min(end - 1.))
    }

    /// Switching sides, expanding context and refreshing can all move the
    /// same source line. Keep both the top line and an explicit file jump
    /// on the last page, where several headers share one scroll position.
    fn relayout(&mut self, cx: &App, update: impl FnOnce(&mut Self)) {
        let top = self.anchor(self.scroll_y).filter(|_| self.scroll_y > 0.);
        let reading = self.reading_y.and_then(|y| self.anchor(y));
        update(self);
        self.refold(cx);
        if let Some(y) = top.and_then(|anchor| self.locate(anchor)) {
            self.scroll_y = y;
        }
        self.reading_y = reading.and_then(|anchor| self.locate(anchor));
        // The header we jumped to may have shared the last screenful with
        // many unloaded files. Once those files grow, following just the
        // old top row can leave the jump target completely offscreen.
        if let (Some(y), Some(geo)) = (self.reading_y, self.geo) {
            if y < self.scroll_y || y + HEADER_H > self.scroll_y + geo.height() {
                self.scroll_y = y;
            }
        }
        self.clamp_scroll();
    }

    fn refold(&mut self, cx: &App) {
        // A selection stores byte offsets by display row. After folding,
        // adding review controls or swapping layouts, those offsets can
        // land inside a different line's UTF-8 characters.
        self.selection = None;
        self.drag = Drag::None;
        self.pulled_at = None;
        self.remeasure(cx);
    }

    fn remeasure(&mut self, cx: &App) {
        self.reading_y = None;
        self.ruler = None;
        self.wrap_widths = None;
        // Keep navigation and clamping in the same coordinates as paint.
        // The gutter may have changed since the last frame.
        let wrapped = self
            .geo
            .and_then(|g| self.wrapped(self.geometry(rect(g.left, g.top, g.right, g.bottom)), cx));
        self.folded = wrapped.or_else(|| {
            (self.font_size != CODE_SIZE
                || self.picks.is_some()
                || self.review.is_some()
                || self.collapsed.iter().any(|&c| c))
            .then(|| self.display_layout())
        });
    }

    pub fn set_review(
        &mut self,
        review: Option<Rc<jiji_core::review::Status>>,
        cx: &mut Context<Self>,
    ) {
        match (&self.review, &review) {
            (Some(a), Some(b)) if Rc::ptr_eq(a, b) => return,
            (None, None) => return,
            _ => {}
        }
        self.markers = notes::Markers::new(review.as_deref());
        if self.review.is_some() != review.is_some() {
            self.relayout(cx, |s| s.review = review);
        } else {
            self.review = review;
        }
        cx.notify();
    }

    pub fn set_picks(&mut self, picks: Option<Rc<split::Selection>>, cx: &mut Context<Self>) {
        if self.picks == picks {
            return;
        }
        let mode_changed = picks.is_some() != self.picks.is_some();
        if mode_changed {
            self.relayout(cx, |s| s.picks = picks);
        } else {
            self.picks = picks;
        }
        cx.notify();
    }

    pub fn set_text_layout(&mut self, wrap: bool, size: u8, cx: &mut Context<Self>) {
        if self.wrap == wrap && self.font_size == size {
            return;
        }
        let row = self.layout().row_at(self.scroll_y);
        let reading = self.reading_y.map(|y| self.layout().row_at(y));
        self.wrap = wrap;
        self.font_size = size;
        self.metrics = None;
        self.pan.fill(None);
        self.shaped.clear();
        // Zoom and wrapping preserve row identity and text selection.
        self.remeasure(cx);
        self.scroll_y = self.layout().tops[row];
        self.reading_y = reading.map(|row| self.layout().tops[row]);
        cx.notify();
    }

    fn wrapped(&mut self, geo: Geo, cx: &App) -> Option<Layout> {
        if !self.wrap || self.base_layout().rows.is_empty() {
            return None;
        }
        let margin = CODE_PAD_L + CODE_PAD_R;
        let widths = (
            (geo.right - geo.full_code - margin).max(1.),
            (geo.right - geo.right_code - margin)
                .min(geo.mid - geo.left_code - margin)
                .max(1.),
        );
        if self.wrap_widths == Some(widths) {
            return None;
        }
        let revision = self.source.as_ref().map_or("-", |s| s.id.as_str());
        let mut layout = self.display_layout();
        let metrics = self.metrics.as_mut()?;
        crate::headless::timing("wrap-start", revision, widths.0 as usize);
        let mut wrapper = cx
            .text_system()
            .line_wrapper(metrics.code.clone(), px(metrics.size));
        layout.wrap(|id, split| {
            let width = if split { widths.1 } else { widths.0 };
            let line = &self.doc.lines[id as usize];
            if line.ascii() && line.cols as f32 * metrics.ch <= width {
                return Wraps::Measured(Vec::new());
            }
            if line.text.len() > 8192 && metrics.ch > 0. {
                return shaping::long_wraps(line, width, metrics);
            }
            Wraps::Measured(
                wrapper
                    .wrap_line(
                        &[gpui::LineFragment::Text { text: &line.text }],
                        px(width),
                        gpui::IndentAdjustment::NoIndent,
                    )
                    .map(|b| b.ix)
                    .collect(),
            )
        });
        crate::headless::timing("wrap-end", revision, layout.height() as usize);
        self.wrap_widths = Some(widths);
        Some(layout)
    }

    fn reflow(&mut self, geo: Geo, cx: &App) {
        let Some(layout) = self.wrapped(geo, cx) else {
            return;
        };
        // A resize can move a match thousands of visual rows within
        // the same source line. Follow the byte at the previous top edge.
        let previous = self.layout();
        let rewrap = |y: f32| {
            let row = previous.row_at(y);
            let offset = y - previous.tops[row];
            let part = (offset / previous.line_h) as usize;
            if let Some(cut) = part.checked_sub(1) {
                for cell in previous.rows[row].cells() {
                    if let Some(byte) = previous.breaks(cell.line).get(cut) {
                        let next = layout.breaks(cell.line).part_at(byte);
                        let within = offset - part as f32 * previous.line_h;
                        return layout.offset_in_row(row, next as f32 * layout.line_h + within);
                    }
                }
            }
            layout.offset_in_row(row, offset)
        };
        let mut top = rewrap(self.scroll_y);
        let mut reading = self.reading_y.map(rewrap);
        // A much narrower viewport may no longer fit both the old top
        // byte and a visible Find result. Keep the result in sight, but
        // never jump back to one the reader has already scrolled past.
        if let (
            Some(old),
            Some(FindMatch {
                file,
                line: Some((id, range)),
            }),
        ) = (self.geo, self.find.get(&self.doc, self.find_current))
        {
            if let Some(row) = previous.row_of_line(file, id) {
                let hit = |layout: &Layout| {
                    let part = layout.breaks(id).part_at(range.start as usize);
                    layout.tops[row] + part as f32 * layout.line_h
                };
                let before = hit(previous) - self.scroll_y;
                let after = hit(&layout) - top;
                if (0.0..old.height()).contains(&before)
                    && !(HEADER_H..geo.height() - layout.line_h).contains(&after)
                {
                    top = (hit(&layout) - geo.height() / 3.).max(0.);
                    reading = Some(top.max(layout.file_top(file)));
                }
            }
        }
        self.reading_y = reading;
        self.scroll_y = top;
        self.folded = Some(layout);
        self.ruler = None;
    }

    /// Fold or unfold one file's body. The header stays where the reader
    /// has it: collapsing a file being read mid-way lands on its header.
    pub fn toggle_file(&mut self, file: usize, cx: &mut Context<Self>) {
        let Some(slot) = self.collapsed.get_mut(file) else {
            return;
        };
        *slot = !*slot;
        let was_above = self.layout().file_top(file) < self.scroll_y;
        self.refold(cx);
        if was_above {
            self.scroll_y = self.layout().file_top(file);
        }
        self.clamp_scroll();
        self.reading_y = Some(self.layout().file_top(file));
        cx.notify();
    }

    /// Bring a file's header to the top of the surface, unfolding it.
    pub fn scroll_to_file(&mut self, file: usize, cx: &mut Context<Self>) {
        self.requested_anchor = None;
        self.movement.pending = None;
        if file >= self.doc.files.len() {
            return;
        }
        if self.collapsed.get(file).copied().unwrap_or(false) {
            self.collapsed[file] = false;
            self.refold(cx);
        }
        let top = self.layout().file_top(file);
        self.go_to(top, top, cx);
    }

    /// The inbox jumps to the first region, including in an inherited file.
    pub fn reveal_conflict(&mut self, path: &str, cx: &mut Context<Self>) -> bool {
        let Some(file) = self
            .doc
            .files
            .iter()
            .position(|f| f.path == path && f.has_conflict)
        else {
            return false;
        };
        self.scroll_to_file(file, cx);
        let layout = self.layout();
        let start = layout.file_rows[file];
        let end = layout
            .file_rows
            .get(file + 1)
            .copied()
            .unwrap_or(layout.rows.len());
        if let Some(row) =
            (start..end).find(|&row| matches!(layout.rows[row], Row::Region { side: None, .. }))
        {
            let top = layout.tops[row];
            self.region = Some((file, 0));
            self.go_to(top - HEADER_H, top, cx);
        }
        true
    }

    // ── Find ──

    /// Search the diff for `query` (a case-insensitive literal): each
    /// file's path first — the header is a match surface too — then its
    /// lines top to bottom. Returns how many matches there are.
    pub fn set_find(&mut self, query: &str, cx: &mut Context<Self>) -> usize {
        crate::headless::timing("find-start", "-", query.len());
        self.query = query.to_owned();
        self.find = Matches::new(&self.doc, query);
        self.find_current = 0;
        self.ruler = None;
        self.search_other_pages(cx);
        crate::headless::timing("find-end", "-", self.find.len());
        cx.notify();
        self.find.len()
    }

    pub fn clear_find(&mut self, cx: &mut Context<Self>) {
        self.query.clear();
        self.search = search::Search::default();
        if !self.find.is_empty() {
            self.find = Matches::default();
            self.find_current = 0;
            self.ruler = None;
            cx.notify();
        }
    }

    pub fn find_position(&self) -> (usize, usize) {
        self.indexed_position()
            .unwrap_or((self.find_current, self.find.len()))
    }

    /// Step to another match: its file unfolds if collapsed, then it
    /// scrolls to a third of the way down the surface.
    pub fn find_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        if self.indexed_step(delta, cx) {
            return;
        }
        let count = self.find.len() as isize;
        if count == 0 {
            return;
        }
        self.find_current = (self.find_current as isize + delta).rem_euclid(count) as usize;
        self.reveal_match(cx);
    }

    pub fn reveal_match(&mut self, cx: &mut Context<Self>) {
        let Some(found) = self.find.get(&self.doc, self.find_current) else {
            return;
        };
        if self.collapsed.get(found.file).copied().unwrap_or(false) && found.line.is_some() {
            self.collapsed[found.file] = false;
            self.refold(cx);
        }
        let layout = self.layout();
        let y = match &found.line {
            None => layout.file_top(found.file),
            Some((line, range)) => match layout.row_of_line(found.file, *line) {
                Some(row) => {
                    let viewport = self.geo.map_or(600., |geo| geo.height());
                    let part = layout.breaks(*line).part_at(range.start as usize);
                    layout.tops[row] + part as f32 * layout.line_h - viewport / 3.
                }
                None => layout.file_top(found.file),
            },
        };
        if let Some((line, range)) = found.line {
            self.reveal_columns(found.file, line, range);
        }
        self.go_to(y, self.layout().file_top(found.file).max(y), cx);
        crate::headless::timing("find-hit", "-", self.find_current + 1);
    }

    /// Pan a file until a stretch of one of its lines is in view, a third
    /// of the way across the column. A stretch already in view stays put.
    fn reveal_columns(&mut self, file: usize, line: LineId, range: Range<u32>) {
        let (Some(geo), Some(metrics)) = (self.geo, self.metrics.as_ref()) else {
            return;
        };
        let Some(line) = self.doc.lines.get(line as usize) else {
            return;
        };
        let x_of = |byte| CODE_PAD_L + line.column(byte) as f32 * metrics.ch;
        let (from, to) = (x_of(range.start), x_of(range.end));
        let visible = self.code_width(&geo, file) - THUMB_ZONE;
        let pan = self.pan_of(file);
        if from < pan + CODE_PAD_L || to > pan + visible - CODE_PAD_R {
            self.set_pan(file, from - visible / 3.);
        }
    }

    /// The single-line text selection, if any: what ⌘F adopts as the
    /// query.
    pub fn selection_on_one_line(&self) -> Option<String> {
        self.selected_text().filter(|text| !text.contains('\n'))
    }

    fn layout(&self) -> &Layout {
        self.folded.as_ref().unwrap_or_else(|| self.base_layout())
    }

    fn max_scroll(&self) -> f32 {
        let viewport = self.geo.map_or(0., |geo| geo.height());
        (self.layout().height() - viewport).max(0.)
    }

    fn max_pan(&self, file: usize) -> f32 {
        if self.wrap {
            return 0.;
        }
        let (Some(geo), Some(metrics), Some(model)) =
            (self.geo, self.metrics.as_ref(), self.doc.files.get(file))
        else {
            return 0.;
        };
        let content = model.max_cols as f32 * metrics.ch + CODE_PAD_L + CODE_PAD_R;
        (content - self.code_width(&geo, file)).max(0.)
    }

    fn paired(&self, file: usize) -> bool {
        self.split && self.doc.files.get(file).is_some_and(|file| file.paired)
    }

    /// The width a file's lines pan within.
    fn code_width(&self, geo: &Geo, file: usize) -> f32 {
        if self.paired(file) {
            geo.mid - geo.left_code
        } else {
            geo.right - geo.full_code
        }
    }

    /// The code column a side's lines sit in: its left and right edge,
    /// short of the vertical thumb's strip.
    fn column(&self, geo: &Geo, file: usize, side: Side) -> (f32, f32) {
        match (self.paired(file), side) {
            (true, Side::Left) => (geo.left_code, geo.mid),
            (true, Side::Right) => (geo.right_code, geo.right - THUMB_ZONE),
            (false, _) => (geo.full_code, geo.right - THUMB_ZONE),
        }
    }

    /// A file's sideways scroll bar, when its lines outrun the column and
    /// there is room under its header to seat one.
    fn pan_bar(&self, file: usize) -> Option<PanBar> {
        let geo = self.geo?;
        let layout = self.layout();
        let max_pan = self.max_pan(file);
        if max_pan <= 0. || file >= layout.file_rows.len() {
            return None;
        }
        let seat = (geo.top + layout.file_bottom(file) - self.scroll_y).min(geo.bottom);
        let body_top = (geo.top + layout.file_top(file) - self.scroll_y).max(geo.top) + HEADER_H;
        if seat - body_top < 2. * layout.line_h {
            return None;
        }
        let right = self.column(&geo, file, Side::Right);
        let (tracks, columns) = if self.paired(file) {
            ([self.column(&geo, file, Side::Left), right], 2)
        } else {
            ([right; 2], 1)
        };
        Some(PanBar {
            file,
            seat,
            pan: self.pan_of(file),
            max_pan,
            tracks,
            columns,
        })
    }

    /// The bar on show: the file's under the pointer, or the one a drag
    /// holds wherever the pointer has gone since.
    fn shown_pan_bar(&self) -> Option<PanBar> {
        let file = match self.drag {
            Drag::Pan(grab) => Some(grab.file),
            _ => self.pointer_file,
        };
        self.pan_bar(file?)
    }

    /// The sideways thumb under a point, held where the point is. The
    /// thumb sits in its own file's rows, so the point names the file.
    fn pan_grab(&self, position: Point<Pixels>) -> Option<PanGrab> {
        let (x, y) = (f32::from(position.x), f32::from(position.y));
        self.pan_bar(self.file_at(y)?)?.grab(x, y)
    }

    /// A file's pan offset, held inside its current range (the range
    /// moves with the window width and the layout).
    fn pan_of(&self, file: usize) -> f32 {
        let max = self.max_pan(file);
        if max <= 0. {
            return 0.;
        }
        if let Some(Some(pan)) = self.pan.get(file) {
            return pan.clamp(0., max);
        }
        let (Some(geo), Some(metrics), Some(model)) =
            (self.geo, self.metrics.as_ref(), self.doc.files.get(file))
        else {
            return 0.;
        };
        if model.max_cols > 2048 && model.lines.len() == 2 && model.added == 1 && model.removed == 1
        {
            // A minified file may have hundreds of thousands of identical
            // columns before its only edit. Leave short lines at the left
            // edge and respect any manual pan, including a return to zero.
            for id in model.lines.clone() {
                let line = &self.doc.lines[id as usize];
                if let Some(change) = line.changed.first() {
                    let x = line.column(change.start) as f32 * metrics.ch;
                    let width = self.code_width(&geo, file);
                    if x > width - THUMB_ZONE - CODE_PAD_L - CODE_PAD_R {
                        return (x - width / 3.).clamp(0., max);
                    }
                }
            }
        }
        0.
    }

    fn set_pan(&mut self, file: usize, pan: f32) {
        let max = self.max_pan(file);
        if let Some(slot) = self.pan.get_mut(file) {
            *slot = Some(pan.clamp(0., max));
        }
    }

    fn clamp_scroll(&mut self) {
        self.scroll_y = self.scroll_y.clamp(0., self.max_scroll());
    }

    pub fn scroll_to(&mut self, y: f32, cx: &mut Context<Self>) {
        self.reading_y = None;
        self.scroll_y = y;
        self.clamp_scroll();
        cx.notify();
    }

    fn go_to(&mut self, scroll: f32, target: f32, cx: &mut Context<Self>) {
        self.scroll_to(scroll, cx);
        self.reading_y = Some(target);
    }

    /// The text line a row shows on a side, if it shows one.
    fn text_line(&self, row: usize, side: Side) -> Option<LineId> {
        match self.layout().rows.get(row)? {
            Row::Line { line, .. } => Some(*line),
            Row::Split { left, right } => match side {
                Side::Left => left.map(|cell| cell.line),
                Side::Right => right.map(|cell| cell.line),
            },
            _ => None,
        }
    }

    // ── Actions ──

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    pub fn selected_text(&self) -> Option<String> {
        let selection = self.selection?;
        let (start, end) = selection.ordered();
        if start == end {
            return None;
        }
        let mut out = String::new();
        let mut first = true;
        for row in start.row..=end.row {
            let Some(id) = self.text_line(row, selection.side) else {
                continue;
            };
            let line = &self.doc.lines[id as usize];
            let len = line.text.len();
            let from = if row == start.row {
                start.col.min(len)
            } else {
                0
            };
            let to = if row == end.row {
                end.col.min(len)
            } else {
                len
            };
            if !first {
                out.push('\n');
            }
            first = false;
            out.push_str(&line.source_slice(from..to.max(from)));
        }
        (!out.is_empty()).then_some(out)
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        let side = self.selection.map_or(Side::Right, |s| s.side);
        let last = self.layout().rows.len().saturating_sub(1);
        let col = self
            .text_line(last, side)
            .map_or(0, |id| self.doc.lines[id as usize].text.len());
        self.selection = Some(Selection {
            anchor: Pos { row: 0, col: 0 },
            head: Pos { row: last, col },
            side,
        });
        cx.notify();
    }

    pub fn set_split(&mut self, split: bool, cx: &mut Context<Self>) {
        if split == self.split {
            return;
        }
        self.relayout(cx, |s| s.split = split);
        cx.notify();
    }

    fn page(&self) -> f32 {
        let line_h = self.layout().line_h;
        (self.geo.map_or(600., |geo| geo.height()) - 2. * line_h).max(line_h)
    }

    fn page_down(&mut self, _: &PageDown, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to(self.scroll_y + self.page(), cx);
    }

    fn page_up(&mut self, _: &PageUp, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to(self.scroll_y - self.page(), cx);
    }

    fn scroll_top(&mut self, _: &ScrollTop, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to(0., cx);
    }

    fn scroll_bottom(&mut self, _: &ScrollBottom, _: &mut Window, cx: &mut Context<Self>) {
        self.scroll_to(f32::MAX, cx);
    }

    fn jump(&mut self, hunk: bool, forward: bool, cx: &mut Context<Self>) {
        let from = self.reading_y.unwrap_or(self.scroll_y);
        if let Some(y) = self.layout().jump(from, hunk, forward) {
            self.go_to(y, y, cx);
        }
    }

    // ── Input ──

    fn on_scroll(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        self.drop_tip(cx);
        let (dx, dy) = self.wheel.travel(event, self.layout().line_h * 2.5);
        // Sideways travel pans the file under the pointer.
        let file = self.geo.map_or(0, |geo| {
            let y = f32::from(event.position.y) - geo.top + self.scroll_y;
            self.layout().file_of(self.layout().row_at(y))
        });
        let before = (self.scroll_y, self.pan_of(file));
        self.scroll_y -= dy;
        self.clamp_scroll();
        if before.0 != self.scroll_y {
            self.reading_y = None;
        }
        self.set_pan(file, before.1 - dx);
        // The rows moved under a still pointer: it may be over another
        // file now.
        let pointer_file = self.file_at(f32::from(event.position.y));
        if before != (self.scroll_y, self.pan_of(file)) || pointer_file != self.pointer_file {
            self.pointer_file = pointer_file;
            self.pan_hover = self.drag == Drag::None && self.pan_grab(event.position).is_some();
            cx.notify();
        }
    }

    /// The file whose rows sit at window height `y`.
    fn file_at(&self, y: f32) -> Option<usize> {
        let geo = self.geo?;
        let layout = self.layout();
        if layout.file_rows.is_empty() || y < geo.top || y > geo.bottom {
            return None;
        }
        Some(layout.file_of(layout.row_at(y - geo.top + self.scroll_y)))
    }

    fn thumb(&self) -> Option<(f32, f32)> {
        let geo = self.geo?;
        let max = self.max_scroll();
        if max <= 0. {
            return None;
        }
        let viewport = geo.height();
        let height = (viewport * viewport / self.layout().height()).max(28.);
        let top = geo.top + self.scroll_y / max * (viewport - height);
        Some((top, height))
    }

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus, cx);
        self.drop_tip(cx);
        if self.layout().rows.is_empty() {
            return;
        }
        let Some(geo) = self.geo else { return };
        let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
        if let Some(file) = self.header_at(x, y) {
            self.toggle_file(file, cx);
            return;
        }
        if let Some((file, gap, shown, skipped)) = self.gap_at(x, y) {
            self.expand(file, gap, shown, skipped, cx);
            return;
        }
        if x >= geo.right - THUMB_ZONE {
            if let Some((top, height)) = self.thumb() {
                // Off the thumb, the click centers it there and the drag
                // carries on from its middle.
                let grab = if y >= top && y <= top + height {
                    y - top
                } else {
                    height / 2.
                };
                self.drag = Drag::Thumb(grab);
                self.drag_thumb(y, grab);
                cx.notify();
            }
            return;
        }
        // The sideways thumb lies over the code, so only the thumb itself
        // takes the press; the rest of its band still selects text.
        if let Some(grab) = self.pan_grab(event.position) {
            self.drag = Drag::Pan(grab);
            cx.notify();
            return;
        }
        let (pos, side) = self.hit(event.position, None, window, cx);
        let file = self.layout().file_of(pos.row);
        if file < self.doc.files.len() {
            self.reading_y = Some(self.layout().file_top(file).max(self.scroll_y));
        }
        match (event.click_count, self.selection) {
            (1, Some(mut selection)) if event.modifiers.shift => {
                selection.head = self.hit(event.position, Some(selection.side), window, cx).0;
                self.selection = Some(selection);
            }
            (1, _) => {
                self.selection = Some(Selection {
                    anchor: pos,
                    head: pos,
                    side,
                })
            }
            (count, _) => {
                let len_and_word = self.text_line(pos.row, side).map(|id| {
                    let text = &self.doc.lines[id as usize].text;
                    (text.len(), word_at(text, pos.col))
                });
                if let Some((len, word)) = len_and_word {
                    let (from, to) = if count == 2 { word } else { (0, len) };
                    self.selection = Some(Selection {
                        anchor: Pos {
                            row: pos.row,
                            col: from,
                        },
                        head: Pos {
                            row: pos.row,
                            col: to,
                        },
                        side,
                    });
                }
            }
        }
        self.drag = if event.click_count == 1 {
            Drag::Select
        } else {
            Drag::None
        };
        cx.notify();
    }

    fn drag_thumb(&mut self, y: f32, grab: f32) {
        let (Some(geo), Some((_, height))) = (self.geo, self.thumb()) else {
            return;
        };
        let travel = (geo.height() - height).max(1.);
        self.reading_y = None;
        self.scroll_y = (y - grab - geo.top) / travel * self.max_scroll();
        self.clamp_scroll();
    }

    /// The file header under a point, including the pinned header.
    fn header_at(&self, x: f32, y: f32) -> Option<usize> {
        let geo = self.geo?;
        if x < geo.left || x >= geo.right - THUMB_ZONE || y < geo.top || y >= geo.bottom {
            return None;
        }
        let layout = self.layout();
        if layout.rows.is_empty() {
            return None;
        }
        let pinned = layout.file_of(layout.row_at(self.scroll_y));
        if y - geo.top < (layout.file_bottom(pinned) - self.scroll_y).min(HEADER_H) {
            return Some(pinned);
        }
        match layout.rows[layout.row_at(y - geo.top + self.scroll_y)] {
            Row::FileHeader { file } => Some(file as usize),
            _ => None,
        }
    }

    /// Right-click: say what is under the pointer and let the owner offer
    /// a menu. A click inside the selection keeps it; elsewhere it moves
    /// nothing.
    fn on_context(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        window.focus(&self.focus, cx);
        self.drop_tip(cx);
        let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
        let mut target = DiffTarget {
            selection: self.selected_text(),
            ..DiffTarget::default()
        };
        if let Some(file) = self.header_at(x, y) {
            target.file = Some(file);
            target.path = self.doc.files.get(file).map(|f| f.path.to_string());
            target.on_header = true;
        } else if !self.layout().rows.is_empty() {
            let (pos, side) = self.hit(event.position, None, window, cx);
            let layout = self.layout();
            let file = layout.file_of(pos.row);
            target.file = Some(file);
            target.path = self.doc.files.get(file).map(|f| f.path.to_string());
            match &layout.rows[pos.row] {
                Row::Line { old_no, new_no, .. } => {
                    target.old_no = *old_no;
                    target.new_no = *new_no;
                }
                Row::Split { left, right } => match side {
                    Side::Left => target.old_no = left.map(|cell| cell.no),
                    Side::Right => target.new_no = right.map(|cell| cell.no),
                },
                _ => {}
            }
            target.line_text = self
                .text_line(pos.row, side)
                .map(|id| self.doc.lines[id as usize].source_text().to_owned());
        }
        cx.emit(DiffEvent::Context {
            position: event.position,
            target,
        });
    }

    fn on_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        inside: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let held = event.pressed_button == Some(MouseButton::Left);
        let header = if inside && self.drag == Drag::None {
            self.header_at(f32::from(event.position.x), f32::from(event.position.y))
        } else {
            None
        };
        if header != self.header_hover {
            self.header_hover = header;
            cx.notify();
        }
        let resting = header;
        if resting != self.tip.as_ref().map(|tip| tip.file) {
            self.drop_tip(cx);
            self.tip = resting.map(|file| HeaderTip {
                file,
                due: false,
                shown: None,
                _wait: cx.spawn(async move |this, cx| {
                    cx.background_executor()
                        .timer(crate::ui::tooltip::SHOW_DELAY)
                        .await;
                    let _ = this.update(cx, |this, cx| {
                        if let Some(tip) = &mut this.tip {
                            tip.due = true;
                            cx.notify();
                        }
                    });
                }),
            });
        }
        let pointer_file = inside
            .then(|| self.file_at(f32::from(event.position.y)))
            .flatten();
        if pointer_file != self.pointer_file {
            self.pointer_file = pointer_file;
            cx.notify();
        }
        match self.drag {
            Drag::Select if held => {
                if let Some(mut selection) = self.selection {
                    let head = self.hit(event.position, Some(selection.side), window, cx).0;
                    let moved = head != selection.head;
                    selection.head = head;
                    self.selection = Some(selection);
                    // A pointer held at an edge moves no head, yet the
                    // next frame has rows or columns to pull in under it.
                    if moved || self.pull(event.position, &selection) != (0., 0.) {
                        cx.notify();
                    }
                }
            }
            Drag::Thumb(grab) if held => {
                self.drag_thumb(f32::from(event.position.y), grab);
                cx.notify();
            }
            Drag::Pan(grab) if held => {
                if let Some(bar) = self.pan_bar(grab.file) {
                    let left = f32::from(event.position.x) - grab.grab;
                    self.set_pan(grab.file, bar.pan_at(grab.track, left));
                    cx.notify();
                }
            }
            Drag::None => {
                let hover = self.geo.is_some_and(|geo| {
                    let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
                    x >= geo.right - THUMB_ZONE && x <= geo.right && y >= geo.top && y <= geo.bottom
                });
                let pan_hover = inside && self.pan_grab(event.position).is_some();
                if hover != self.thumb_hover || pan_hover != self.pan_hover {
                    self.thumb_hover = hover;
                    self.pan_hover = pan_hover;
                    cx.notify();
                }
            }
            // The button came up outside the window.
            _ => self.drag = Drag::None,
        }
    }

    fn on_mouse_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.drag != Drag::None {
            self.drag = Drag::None;
            self.pulled_at = None;
            self.pan_hover = self.pan_grab(event.position).is_some();
            cx.notify();
        }
    }

    /// Take down a header's tooltip, shown or waiting.
    fn drop_tip(&mut self, cx: &mut Context<Self>) {
        if self.tip.take().is_some_and(|tip| tip.shown.is_some()) {
            cx.notify();
        }
    }

    /// The text position under a window point. `side` pins the answer to
    /// the side a drag began on; otherwise the point picks it.
    fn hit(
        &mut self,
        position: Point<Pixels>,
        side: Option<Side>,
        window: &Window,
        cx: &App,
    ) -> (Pos, Side) {
        let theme = theme(cx);
        let Some(geo) = self.geo else {
            return (Pos { row: 0, col: 0 }, Side::Right);
        };
        let (x, y) = (f32::from(position.x), f32::from(position.y));
        // A drag past either edge selects to the edge row; the autoscroll
        // in `paint` brings more rows under it.
        let y = y.clamp(geo.top, (geo.bottom - 1.).max(geo.top));
        let row = self.layout().row_at(y - geo.top + self.scroll_y);
        let side = side.unwrap_or(if self.paired(self.layout().file_of(row)) && x < geo.mid {
            Side::Left
        } else {
            Side::Right
        });
        let code_x = match &self.layout().rows[row] {
            Row::Split { .. } if side == Side::Left => geo.left_code,
            Row::Split { .. } => geo.right_code,
            _ => geo.full_code,
        };
        let col = match (self.text_line(row, side), self.metrics.as_ref()) {
            (Some(id), Some(metrics)) => {
                let within = y - geo.top + self.scroll_y - self.layout().tops[row];
                let part = (within / self.layout().line_h) as usize;
                let range =
                    self.layout()
                        .fragment(id, part, self.doc.lines[id as usize].text.len());
                let file = self.layout().file_of(row);
                let (range, origin) = shaping::visible_span(
                    &self.doc.lines[id as usize],
                    range,
                    self.pan_of(file),
                    self.code_width(&geo, file),
                    metrics.ch,
                );
                if range.is_empty() {
                    return (
                        Pos {
                            row,
                            col: range.start,
                        },
                        side,
                    );
                }
                let start = range.start;
                let line = self
                    .shaped
                    .code(&self.doc, id, range, metrics, &theme, window);
                start + line.closest_index_for_x(px(x - (code_x + CODE_PAD_L + origin.x(line))))
            }
            _ => 0,
        };
        (Pos { row, col }, side)
    }

    // ── Paint ──

    fn ensure_metrics(&mut self, theme: &Rc<Theme>, window: &Window) {
        if self.metrics.as_ref().is_some_and(|m| Rc::ptr_eq(&m.theme, theme)) {
            return;
        }
        // Another palette: every cached shape carries the old colors.
        self.shaped.clear();
        self.numbers.clear();
        let system = window.text_system();
        let code = font(theme.mono.clone());
        let ui = font(crate::theme::FONT_UI);
        let id = system.resolve_font(&code);
        let advance = |size: f32| {
            system
                .ch_advance(id, px(size))
                .map(f32::from)
                .unwrap_or(size * 0.6)
        };
        let bold = Font {
            weight: FontWeight::SEMIBOLD,
            ..code.clone()
        };
        let size = f32::from(self.font_size);
        self.metrics = Some(Metrics {
            theme: theme.clone(),
            size,
            ch: advance(size),
            ch_xs: advance(size - 1.),
            system: system.clone(),
            advances: HashMap::new(),
            plus: label("+", &bold, size - 1., theme.add_fg, window),
            minus: label("−", &bold, size - 1., theme.del_fg, window),
            code,
            ui,
        });
    }

    /// Where each column of a row starts. A gutter's numbers start clear
    /// of the change's edge stroke down its outer side.
    fn geometry(&self, bounds: Bounds<Pixels>) -> Geo {
        let ch_xs = self.metrics.as_ref().map_or(6.6, |m| m.ch_xs);
        let left = f32::from(bounds.left());
        let right = f32::from(bounds.right());
        // Share one character of space between adjacent line numbers.
        let numw = ((self.doc.digits + 1) as f32 * ch_xs).ceil();
        let signw = (2. * ch_xs).ceil();
        let mid = (left + (right - left) / 2.).floor();
        let inset = EDGE
            + if self.picks.is_some() || self.review.is_some() {
                20.
            } else {
                0.
            };
        Geo {
            left,
            right,
            top: f32::from(bounds.top()),
            bottom: f32::from(bounds.bottom()),
            numw,
            signw,
            full_code: left + inset + 2. * numw + signw,
            mid,
            left_code: left + inset + numw + signw,
            right_code: mid + 1. + inset + numw + signw,
        }
    }

    fn paint(
        &mut self,
        bounds: Bounds<Pixels>,
        controls: &Controls,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let theme = theme(cx);
        let Some(geo) = self.geo else {
            self.pictures.clear(cx);
            return;
        };
        window.paint_quad(fill(bounds, theme.bg1));
        if self.layout().rows.is_empty() {
            self.pictures.clear(cx);
            return;
        }
        #[cfg(feature = "headless")]
        if let Some(source) = &self.source {
            crate::headless::timing("paint-start", &source.id, self.doc.lines.len());
        }
        // Snap to device pixels so glyphs land on the same grid every frame.
        let scale = window.scale_factor();
        let scroll = (self.scroll_y * scale).round() / scale;
        let split = self.split;
        let selection = self.selection.filter(|s| s.anchor != s.head);
        let thumb = self.thumb();
        // A small diff doesn't need a miniature of itself. On long ones,
        // never walk the document on each scroll or search step.
        let show_ruler = thumb.is_some()
            && (!self.find.is_empty() || self.layout().height() >= 2. * geo.height());
        if show_ruler && self.ruler.is_none() {
            self.ruler = Some(Ruler::build(self.layout(), &self.find, &self.collapsed));
        }
        let thumb_hot = self.thumb_hover || matches!(self.drag, Drag::Thumb(_));
        let theme = &*theme;
        let header_hover = self.header_hover;
        // Read where the pointer is now rather than where it last moved:
        // the rows shift under a still pointer when a tray opens above.
        let mouse = window.mouse_position();
        self.pointer_file = bounds
            .contains(&mouse)
            .then(|| self.file_at(f32::from(mouse.y)))
            .flatten();
        let pan_bar = self.shown_pan_bar();
        let pan_hot = self.pan_hover || matches!(self.drag, Drag::Pan(_));
        let stale = self.stale;
        // How far into their loops animated pictures are; `next_frame` is
        // how soon the first of those on screen moves on.
        let playing = self.shown_at.elapsed();
        let region = self.region;
        let collapsed = self.collapsed.clone();
        let find = &self.find;
        let current = self.find_current;

        // The visible row range, and the pan offset of each file it
        // touches.
        let (first, last, first_file, pans) = {
            let layout = self.layout();
            let first = layout.row_at(scroll);
            let mut last = first;
            while last < layout.rows.len() && layout.tops[last] < scroll + geo.height() {
                last += 1;
            }
            let first_file = layout.file_of(first);
            let last_file = layout.file_of(last.saturating_sub(1)).max(first_file);
            let pans: Vec<f32> = (first_file..=last_file)
                .map(|file| (self.pan_of(file) * scale).round() / scale)
                .collect();
            (first, last, first_file, pans)
        };

        // Clicking an already visible file should still select it. Manual
        // scrolling returns the reading line to the top of the viewport.
        self.reading_y = self
            .reading_y
            .filter(|y| *y >= scroll - 1. && *y < scroll + geo.height());
        let active = self.reading_y.map_or(first_file, |y| {
            let layout = self.layout();
            layout.file_of(layout.row_at(y))
        });
        if active != self.active_file {
            self.active_file = active;
            cx.emit(DiffEvent::ActiveFile(active));
        }

        let Self {
            doc,
            folded,
            shaped,
            numbers,
            pictures,
            metrics,
            ..
        } = self;
        let metrics = metrics.as_ref().expect("metrics resolved above");
        let layout = folded
            .as_ref()
            .unwrap_or(if split { &doc.split } else { &doc.unified });
        let lines = &doc.lines;
        let files = &doc.files;

        let row_y = |row: usize| geo.top + layout.tops[row] - scroll;
        let header = |file: usize, y: f32| HeaderPaint {
            file: &files[file],
            index: file,
            y,
            collapsed: collapsed.get(file).copied().unwrap_or(false),
            active: file == active && files.len() > 1,
            hover: header_hover == Some(file),
            path_hit: find.header(file).map(|index| index == current),
            controls_left: controls.left.get(&layout.file_rows[file]).copied(),
        };

        // Headers that could not show their path whole this frame.
        let mut clipped = Vec::new();
        let mut next_frame: Option<Duration> = None;

        // Pass 1 — everything but code text: fills, gutter rails, numbers,
        // signs, seams and file headers.
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for row in first..last {
                let y = row_y(row);
                let height = layout.tops[row + 1] - layout.tops[row];
                match &layout.rows[row] {
                    Row::Pad => {}
                    Row::PickHunk(_) => {
                        window.paint_quad(fill(
                            rect(geo.left, y, geo.right, y + height),
                            theme.bg_well,
                        ));
                    }
                    Row::FileHeader { file } => {
                        let file = *file as usize;
                        if header(file, y).paint(&geo, metrics, theme, window, cx) {
                            clipped.push(file);
                        }
                    }
                    Row::Region {
                        text, side, index, ..
                    } => {
                        // A conflict region opens with its ordinal; each
                        // side is captioned with what it is measured from.
                        let height = if side.is_some() { SIDE_H } else { REGION_H };
                        window.paint_quad(fill(
                            rect(geo.left, y, geo.right, y + height),
                            if side.is_some() {
                                theme.recess
                            } else if region == Some((layout.file_of(row), *index)) {
                                theme.accent_dim
                            } else {
                                Theme::fade(theme.danger, 0.08)
                            },
                        ));
                        let medium = Font {
                            weight: FontWeight::MEDIUM,
                            ..metrics.ui.clone()
                        };
                        let name = label(
                            text.clone(),
                            &medium,
                            XS,
                            if side.is_some() {
                                theme.text2
                            } else {
                                theme.danger
                            },
                            window,
                        );
                        let x = geo.left + 16.;
                        name.paint(
                            point(px(x), px(y)),
                            px(height),
                            TextAlign::Left,
                            None,
                            window,
                            cx,
                        )
                        .ok();
                        if let Some((_, caption)) = side {
                            label(caption.clone(), &metrics.ui, XS, theme.text3, window)
                                .paint(
                                    point(px(x + f32::from(name.width) + 10.), px(y)),
                                    px(height),
                                    TextAlign::Left,
                                    None,
                                    window,
                                    cx,
                                )
                                .ok();
                        }
                    }
                    Row::Gap {
                        skipped,
                        context,
                        expand,
                    } => {
                        window.paint_quad(fill(
                            rect(geo.left, y, geo.right, y + GAP_H),
                            theme.recess,
                        ));
                        let code = if split && files[layout.file_of(row)].paired {
                            geo.left_code
                        } else {
                            geo.full_code
                        };
                        // An expandable gap uses the same arrows as the tree.
                        // A plain break has no control to suggest.
                        let center = (geo.left + code) / 2.;
                        if expand.is_some() {
                            window.paint_quad(fill(
                                rect(geo.left, y, code, y + GAP_H),
                                theme.accent_dim,
                            ));
                            let glyph = if *skipped == 0 {
                                IconName::CollapseFolders
                            } else {
                                IconName::ExpandFolders
                            };
                            let top = (y + (GAP_H - 14.) / 2.).round();
                            let _ = window.paint_svg(
                                rect(center - 7., top, center + 7., top + 14.),
                                glyph.path(),
                                None,
                                TransformationMatrix::unit(),
                                theme.accent_strong,
                                cx,
                            );
                        } else {
                            let fold = label("⋯", &metrics.ui, SMALL, theme.text3, window);
                            let x = center - f32::from(fold.width) / 2.;
                            fold.paint(
                                point(px(x), px(y)),
                                px(GAP_H),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            )
                            .ok();
                        }
                        // Reserve the controls and the count before fitting
                        // the surrounding function or hunk name.
                        let mut x = code + CODE_PAD_L;
                        let right = controls.left.get(&row).copied().unwrap_or(geo.right) - 10.;
                        let count = if *skipped == 0 {
                            expand.map_or(0, |(_, shown)| shown)
                        } else {
                            *skipped
                        };
                        let mut caption = label(
                            crate::logic::text::counted(count as usize, "unchanged line"),
                            &metrics.ui,
                            XS,
                            theme.text3,
                            window,
                        );
                        if f32::from(caption.width) > right - x {
                            caption = label(
                                crate::logic::text::counted(count as usize, "line"),
                                &metrics.ui,
                                XS,
                                theme.text3,
                                window,
                            );
                        }
                        if f32::from(caption.width) > right - x {
                            continue;
                        }
                        let room = right - x - f32::from(caption.width) - 12.;
                        if let Some(context) = context.as_ref().filter(|_| room >= 36.) {
                            let shape = |s: &str| {
                                label(s.to_owned(), &metrics.code, XS, theme.text2, window)
                            };
                            let text = &context[..context.floor_char_boundary(256)];
                            if let Some(text) = elide_end(text, room, &shape) {
                                let symbol = shape(&text);
                                symbol
                                    .paint(
                                        point(px(x), px(y)),
                                        px(GAP_H),
                                        TextAlign::Left,
                                        None,
                                        window,
                                        cx,
                                    )
                                    .ok();
                                x += f32::from(symbol.width) + 12.;
                            }
                        }
                        caption
                            .paint(
                                point(px(x), px(y)),
                                px(GAP_H),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            )
                            .ok();
                    }
                    Row::Image { file } => {
                        // Old and new side by side as plain hairlined
                        // boxes: the pictures carry the content, the
                        // caption labels the add/remove hues.
                        let Some(sides) = files
                            .get(*file as usize)
                            .and_then(|file| file.images.as_ref())
                        else {
                            continue;
                        };
                        let present = sides.iter().flatten().count().max(1) as f32;
                        let room = (geo.right - geo.left - 32. - 16. * (present - 1.)) / present;
                        let box_w = room.clamp(80., 480.);
                        let box_h = IMAGE_MAX_H + 24.;
                        let mut x = geo.left + 16.;
                        for (side, which) in sides.iter().zip(["Old", "New"]) {
                            let Some(side) = side else {
                                continue;
                            };
                            let frame = rect(x, y + 16., x + box_w, y + 16. + box_h);
                            window.paint_quad(quad(
                                frame,
                                px(0.),
                                theme.recess,
                                px(1.),
                                theme.border2,
                                BorderStyle::Solid,
                            ));
                            let mut caption = vec![(
                                which.to_owned(),
                                if which == "Old" {
                                    theme.del_fg
                                } else {
                                    theme.add_fg
                                },
                            )];
                            // Decoded the first time it is drawn; `None`
                            // until then.
                            let decoded = side
                                .picture
                                .as_ref()
                                .map_err(|why| *why)
                                .and_then(|picture| pictures.draw(picture, window, cx).transpose());
                            match decoded {
                                Ok(Some(decoded)) => {
                                    let (width, height) = decoded.original;
                                    let (w, h) = (
                                        width as f32 / window.scale_factor(),
                                        height as f32 / window.scale_factor(),
                                    );
                                    // Fit inside the box; never enlarge
                                    // past the picture's own pixels.
                                    let scale = ((box_w - 24.) / w.max(1.))
                                        .min(IMAGE_MAX_H / h.max(1.))
                                        .min(window.scale_factor());
                                    let (w, h) = (w * scale, h * scale);
                                    let left = x + (box_w - w) / 2.;
                                    let top = y + 16. + (box_h - h) / 2.;
                                    let area = rect(left, top, left + w, top + h);
                                    if !decoded.opaque {
                                        paint_checker(area, theme, window);
                                    }
                                    let (frame, holds) = frame_at(&decoded.image, playing);
                                    if let Some(holds) = holds {
                                        next_frame =
                                            Some(next_frame.map_or(holds, |next| holds.min(next)));
                                    }
                                    let painted = window.paint_image(
                                        area,
                                        area,
                                        gpui::Corners::default(),
                                        decoded.image,
                                        frame,
                                        false,
                                    );
                                    #[cfg(feature = "headless")]
                                    if painted.is_ok() {
                                        if let Some(source) = &self.source {
                                            crate::headless::timing(
                                                "image-painted",
                                                &source.id,
                                                usize::from(which == "New"),
                                            );
                                        }
                                    }
                                    let _ = painted;
                                    if decoded.first_only {
                                        caption.push(("First frame".to_owned(), theme.text2));
                                    }
                                    caption.push((format!("{width}×{height}"), theme.text3));
                                }
                                state => {
                                    let note = match state {
                                        Err(why) => why.note(&side.mime),
                                        Ok(_) => "Loading…".to_owned(),
                                    };
                                    let note = elide_end(&note, box_w - 16., &|text| {
                                        label(
                                            text.to_owned(),
                                            &metrics.ui,
                                            SMALL,
                                            theme.text3,
                                            window,
                                        )
                                    })
                                    .unwrap_or_default();
                                    let shaped =
                                        label(note, &metrics.ui, SMALL, theme.text3, window);
                                    let left = x + (box_w - f32::from(shaped.width)) / 2.;
                                    shaped
                                        .paint(
                                            point(px(left), px(y + 16. + box_h / 2. - 9.)),
                                            px(18.),
                                            TextAlign::Left,
                                            None,
                                            window,
                                            cx,
                                        )
                                        .ok();
                                }
                            }
                            caption.push((side.size.clone(), theme.text3));
                            // Keep both sides legible in a narrow pane.
                            // Status has priority over dimensions and byte size.
                            let (mut cx_x, mut line) = (x, 0);
                            for (text, color) in caption {
                                let shaped = label(text, &metrics.ui, XS, color, window);
                                let width = f32::from(shaped.width);
                                if width > box_w {
                                    continue;
                                }
                                if cx_x + width > x + box_w {
                                    if line == 1 {
                                        break;
                                    }
                                    cx_x = x;
                                    line += 1;
                                }
                                shaped
                                    .paint(
                                        point(
                                            px(cx_x),
                                            px(y + 16. + box_h + 6. + line as f32 * 15.),
                                        ),
                                        px(18.),
                                        TextAlign::Left,
                                        None,
                                        window,
                                        cx,
                                    )
                                    .ok();
                                cx_x += width + 12.;
                            }
                            x += box_w + 16.;
                        }
                    }
                    Row::Note { text, danger } => {
                        let color = if *danger { theme.danger } else { theme.text3 };
                        if *danger {
                            window.paint_quad(fill(
                                rect(geo.left, y, geo.right, y + NOTE_H),
                                Hsla {
                                    a: 0.08,
                                    ..theme.danger
                                },
                            ));
                        }
                        label(text.clone(), &metrics.ui, SMALL, color, window)
                            .paint(
                                point(px(geo.left + 16.), px(y)),
                                px(NOTE_H),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            )
                            .ok();
                    }
                    Row::Line {
                        kind,
                        old_no,
                        new_no,
                        ..
                    } => {
                        let rail = Rail {
                            x: geo.left,
                            code: geo.full_code,
                            end: geo.right,
                            y,
                            height,
                        };
                        rail.fill(*kind, theme, window);
                        for (slot, no) in [old_no, new_no].into_iter().enumerate() {
                            if let Some(no) = no {
                                let right_edge =
                                    geo.full_code - geo.signw - (1 - slot) as f32 * geo.numw;
                                paint_number(
                                    numbers, *no, *kind, right_edge, y, metrics, theme, window, cx,
                                );
                            }
                        }
                        paint_sign(
                            *kind,
                            geo.full_code - geo.signw,
                            y,
                            &geo,
                            metrics,
                            window,
                            cx,
                        );
                    }
                    Row::Split { left, right } => {
                        window.paint_quad(fill(
                            rect(geo.mid, y, geo.mid + 1., y + height),
                            theme.border2,
                        ));
                        let panes = [
                            (left, geo.left, geo.left_code, geo.mid),
                            (right, geo.mid + 1., geo.right_code, geo.right),
                        ];
                        for (cell, x, code, end) in panes {
                            let Some(cell) = cell else {
                                // No counterpart on this side: "nothing
                                // here", not an empty line.
                                window.paint_quad(fill(rect(x, y, end, y + height), theme.recess));
                                continue;
                            };
                            Rail {
                                x,
                                code,
                                end,
                                y,
                                height,
                            }
                            .fill(cell.kind, theme, window);
                            paint_number(
                                numbers,
                                cell.no,
                                cell.kind,
                                code - geo.signw,
                                y,
                                metrics,
                                theme,
                                window,
                                cx,
                            );
                            paint_sign(
                                cell.kind,
                                code - geo.signw,
                                y,
                                &geo,
                                metrics,
                                window,
                                cx,
                            );
                        }
                    }
                }
            }
        });

        // Pass 2 — code text, one clipped column at a time. Text slides
        // under the column's mask on the shared pan offset; the rails
        // painted above never move.
        let columns: &[(Column, f32, f32)] = if split {
            &[
                (Column::Left, geo.left_code, geo.mid),
                (Column::Right, geo.right_code, geo.right),
                (Column::Full, geo.full_code, geo.right),
            ]
        } else {
            &[(Column::Full, geo.full_code, geo.right)]
        };
        #[cfg(feature = "headless")]
        let mut painted_syntax = false;
        for &(column, code_x, end) in columns {
            let mask = ContentMask {
                bounds: rect(code_x, geo.top, end, geo.bottom).intersect(&bounds),
            };
            window.with_content_mask(Some(mask), |window| {
                for row in first..last {
                    let (id, kind, side) = match (&layout.rows[row], column) {
                        (Row::Line { line, kind, .. }, Column::Full) => (*line, *kind, None),
                        (
                            Row::Split {
                                left: Some(cell), ..
                            },
                            Column::Left,
                        ) => (cell.line, cell.kind, Some(Side::Left)),
                        (
                            Row::Split {
                                right: Some(cell), ..
                            },
                            Column::Right,
                        ) => (cell.line, cell.kind, Some(Side::Right)),
                        _ => continue,
                    };
                    let top = row_y(row);
                    let pan = pans[layout.file_of(row) - first_file];
                    let line = &lines[id as usize];
                    let first_part = ((geo.top - top) / layout.line_h) as usize;
                    let parts = layout.breaks(id).len() + 1;
                    let last_part = parts.min(((geo.bottom - top) / layout.line_h).ceil() as usize);
                    for part in first_part..last_part {
                        let y = top + part as f32 * layout.line_h;
                        let span = layout.fragment(id, part, line.text.len());
                        let (span, origin) =
                            shaping::visible_span(line, span, pan, end - code_x, metrics.ch);
                        // Check before shaping. A marker arriving later on
                        // another thread must not turn a plain paint into a hit.
                        #[cfg(feature = "headless")]
                        let styled = !painted_syntax && {
                            let marks = doc.marks(id);
                            let first =
                                marks.partition_point(|m| m.range.end as usize <= span.start);
                            marks[first..]
                                .iter()
                                .take_while(|m| (m.range.start as usize) < span.end)
                                .any(|m| theme.syn(m.class).is_some())
                        };
                        let text = (!span.is_empty())
                            .then(|| shaped.code(doc, id, span.clone(), metrics, theme, window));
                        let origin_x = code_x + CODE_PAD_L + text.map_or(0., |t| origin.x(t));
                        let x_at = |index: usize| {
                            origin_x
                                + text.as_ref().map_or(0., |t| {
                                    f32::from(t.x_for_index(
                                        index.clamp(span.start, span.end) - span.start,
                                    ))
                                })
                        };

                        let mut highlight = |range: &Range<u32>, color: Hsla| {
                            if range.end as usize <= span.start || range.start as usize >= span.end
                            {
                                return;
                            }
                            let area = rect(
                                x_at(range.start as usize),
                                y + 1.,
                                x_at(range.end as usize),
                                y + layout.line_h - 1.,
                            );
                            window.paint_quad(quad(
                                area,
                                px(2.),
                                color,
                                px(0.),
                                color,
                                BorderStyle::default(),
                            ));
                        };
                        let word = match kind {
                            Kind::Added => theme.add_word,
                            Kind::Removed => theme.del_word,
                            Kind::Context => theme.bg1,
                        };
                        for range in &line.changed {
                            highlight(range, word);
                        }
                        find.highlights(
                            layout.file_of(row),
                            id,
                            &line.text,
                            &span,
                            current,
                            |active, range| {
                                highlight(
                                    &range,
                                    Theme::fade(theme.warn, if active { 0.55 } else { 0.28 }),
                                );
                            },
                        );

                        if let Some(selection) =
                            selection.filter(|s| side.is_none_or(|side| side == s.side))
                        {
                            let (start, end_pos) = selection.ordered();
                            if row >= start.row && row <= end_pos.row {
                                let len = line.text.len();
                                let from = if row == start.row {
                                    start.col.min(len)
                                } else {
                                    0
                                };
                                let to = if row == end_pos.row {
                                    end_pos.col.min(len)
                                } else {
                                    len
                                };
                                // A selection running on to the next row also
                                // covers this row's line break.
                                let tail = if row < end_pos.row && part + 1 == parts {
                                    metrics.ch
                                } else {
                                    0.
                                };
                                if to > from || tail > 0. {
                                    window.paint_quad(fill(
                                        rect(
                                            x_at(from),
                                            y,
                                            x_at(to.max(from)) + tail,
                                            y + layout.line_h,
                                        ),
                                        theme.selection,
                                    ));
                                }
                            }
                        }

                        if let Some(text) = &text {
                            let painted = text.paint(
                                point(px(origin_x), px(y)),
                                px(layout.line_h),
                                TextAlign::Left,
                                None,
                                window,
                                cx,
                            );
                            #[cfg(feature = "headless")]
                            if styled && painted.is_ok() {
                                painted_syntax = true;
                            }
                            let _ = painted;
                        }
                    }
                }
            });
        }

        // The header of the file under the top edge stays pinned while its
        // lines pass, and is pushed off by the next file's header.
        if !layout.file_rows.is_empty() {
            let file = layout.file_of(first);
            if layout.file_top(file) - scroll < 0. {
                let pinned = (layout.file_bottom(file) - scroll - HEADER_H).min(0.);
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    if header(file, geo.top + pinned).paint(&geo, metrics, theme, window, cx) {
                        clipped.push(file);
                    }
                });
            }
        }

        // Overlay scroll thumbs.
        let thumb_color = |hot: bool| {
            if hot {
                theme.scrollbar_hover
            } else {
                theme.scrollbar
            }
        };
        if let Some((top, height)) = thumb {
            if let Some(ruler) = self.ruler.as_ref().filter(|_| show_ruler) {
                ruler.paint(&geo, theme, window);
            }
            let (left, right) = if show_ruler {
                (geo.right - 12., geo.right - 6.)
            } else {
                (geo.right - 10., geo.right - 2.)
            };
            window.paint_quad(quad(
                rect(left, top + 2., right, top + height - 2.),
                px(4.),
                thumb_color(thumb_hot),
                px(0.),
                thumb_color(thumb_hot),
                BorderStyle::default(),
            ));
        }
        // The sideways thumbs of the file under the pointer, when it
        // pans. The other files keep their last line clear.
        if let Some(bar) = pan_bar {
            for &track in bar.tracks() {
                let (x, width) = bar.thumb(track);
                window.paint_quad(quad(
                    rect(x, bar.seat - 10., x + width, bar.seat - 2.),
                    px(4.),
                    thumb_color(pan_hot),
                    px(0.),
                    thumb_color(pan_hot),
                    BorderStyle::default(),
                ));
            }
        }

        shaped.finish_frame();
        if numbers.len() > 1024 {
            numbers.clear();
        }

        // What is shown is on its way out: dim it rather than blank it.
        if stale {
            window.paint_quad(fill(bounds, Theme::fade(theme.bg1, 0.4)));
        }

        pictures.finish_frame(cx);

        // An animated picture on screen asks for a frame when its next one
        // is due; with none on screen, nothing wakes the surface.
        self.animating = next_frame.map(|due| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(due).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
        });

        // The pointer has rested on a header that was cut: name the path
        // whole. The tooltip goes up from the next frame's prepaint, which
        // a notify from paint would not bring.
        if let Some(tip) = self.tip.as_mut() {
            if tip.due && tip.shown.is_none() && clipped.contains(&tip.file) {
                let file = &self.doc.files[tip.file];
                let text = file_title(&file.path, file.renamed_from.as_deref());
                let view = crate::ui::tooltip(text)(window, cx);
                tip.shown = Some((view, window.mouse_position()));
                window.request_animation_frame();
            }
        }
        #[cfg(feature = "headless")]
        if let Some(source) = &self.source {
            if painted_syntax {
                crate::headless::timing("syntax", &source.id, self.doc.lines.len());
            }
            crate::headless::timing("paint", &source.id, self.doc.lines.len());
            crate::headless::timing("scroll-y", &source.id, self.scroll_y.round() as usize);
        }
    }

    /// Where a selection drag is pulling the view, as overshoot in points:
    /// sideways once the pointer is in the belt at either edge of the
    /// selection's column, up or down once it is past the surface. Zero
    /// on an axis with nothing further that way to bring in.
    fn pull(&self, position: Point<Pixels>, selection: &Selection) -> (f32, f32) {
        let Some(geo) = self.geo else {
            return (0., 0.);
        };
        let past = |at: f32, low: f32, high: f32| (at - low).min(0.) + (at - high).max(0.);
        let with_room = |pull: f32, at: f32, max: f32| {
            if (pull < 0. && at > 0.) || (pull > 0. && at < max) {
                pull
            } else {
                0.
            }
        };
        let file = self.layout().file_of(selection.head.row);
        let (x0, x1) = self.column(&geo, file, selection.side);
        // A press in the belt is not a pull until the drag has set off.
        let pull_x = if selection.anchor == selection.head {
            0.
        } else {
            past(position.x.into(), x0 + PULL_BELT, x1 - PULL_BELT)
        };
        let pull_y = past(position.y.into(), geo.top, geo.bottom);
        // Long lines pan within their own file: the one under the head.
        (
            with_room(pull_x, self.pan_of(file), self.max_pan(file)),
            with_room(pull_y, self.scroll_y, self.max_scroll()),
        )
    }

    /// While a selection drag pulls at an edge, move toward it every frame
    /// and extend the selection to what comes into view. The pace follows
    /// the clock, not the display's refresh rate.
    fn tick_autoscroll(&mut self, window: &mut Window, cx: &App) {
        let (Drag::Select, Some(mut selection)) = (self.drag, self.selection) else {
            return;
        };
        let mouse = window.mouse_position();
        let (pull_x, pull_y) = self.pull(mouse, &selection);
        if (pull_x, pull_y) == (0., 0.) {
            self.pulled_at = None;
            return;
        }
        let now = Instant::now();
        let elapsed = self.pulled_at.map_or(1. / 60., |at| {
            now.duration_since(at).as_secs_f32().min(0.05)
        });
        self.pulled_at = Some(now);
        let step = |pull: f32| (pull * PULL_RATE).clamp(-PULL_MAX, PULL_MAX) * elapsed;

        let file = self.layout().file_of(selection.head.row);
        if pull_y != 0. {
            self.reading_y = None;
        }
        self.scroll_y += step(pull_y);
        self.clamp_scroll();
        self.set_pan(file, self.pan_of(file) + step(pull_x));
        selection.head = self.hit(mouse, Some(selection.side), window, cx).0;
        self.selection = Some(selection);
        window.request_animation_frame();
    }
}

/// The word around a byte offset, or the single character there when it is
/// not part of one.
fn word_at(text: &str, col: usize) -> (usize, usize) {
    let is_word = |ch: char| ch.is_alphanumeric() || ch == '_';
    let col = col.min(text.len());
    let mut start = col;
    for (index, ch) in text[..col].char_indices().rev() {
        if !is_word(ch) {
            break;
        }
        start = index;
    }
    let mut end = col;
    for (index, ch) in text[col..].char_indices() {
        if !is_word(ch) {
            break;
        }
        end = col + index + ch.len_utf8();
    }
    if start == end {
        if let Some(ch) = text[col..].chars().next() {
            end = col + ch.len_utf8();
        }
    }
    (start, end)
}

/// A quiet checker under a picture that lets what is behind it show,
/// drawn from the recess its box sits on, so transparency reads as
/// transparency in every theme without shouting.
fn paint_checker(area: Bounds<Pixels>, theme: &Theme, window: &mut Window) {
    const CELL: f32 = 7.;
    let dark = Theme::blend(theme.text1, 0.06, theme.recess);
    let (left, top) = (f32::from(area.left()), f32::from(area.top()));
    let (right, bottom) = (f32::from(area.right()), f32::from(area.bottom()));
    window.paint_quad(fill(area, theme.recess));
    let (mut row, mut y) = (0, top);
    while y < bottom {
        let (mut col, mut x) = (row % 2, left + (row % 2) as f32 * CELL);
        while x < right {
            window.paint_quad(fill(
                rect(x, y, (x + CELL).min(right), (y + CELL).min(bottom)),
                dark,
            ));
            col += 2;
            x = left + col as f32 * CELL;
        }
        row += 1;
        y = top + row as f32 * CELL;
    }
}

/// The change's edge stroke down a gutter's outer side, and the room the
/// numbers leave it.
const EDGE_STROKE: f32 = 3.;
const EDGE: f32 = EDGE_STROKE + 2.;

/// One row's gutter rail and code fill. Changed lines speak through three
/// redundant channels — fill, tinted rail, sign.
struct Rail {
    x: f32,
    code: f32,
    end: f32,
    y: f32,
    height: f32,
}

impl Rail {
    fn fill(&self, kind: Kind, theme: &Theme, window: &mut Window) {
        let (rail, tint) = match kind {
            Kind::Context => (theme.gutter_surface, None),
            Kind::Added => (theme.add_gutter, Some(theme.add_bg)),
            Kind::Removed => (theme.del_gutter, Some(theme.del_bg)),
        };
        window.paint_quad(fill(
            rect(self.x, self.y, self.code, self.y + self.height),
            rail,
        ));
        if let Some(tint) = tint {
            window.paint_quad(fill(
                rect(self.code, self.y, self.end, self.y + self.height),
                tint,
            ));
            // The change's edge: a solid stroke in its side's hue down the
            // gutter's outer edge, so runs of changes read as blocks from
            // across the room.
            let edge = if kind == Kind::Added {
                theme.add_fg
            } else {
                theme.del_fg
            };
            window.paint_quad(fill(
                rect(self.x, self.y, self.x + EDGE_STROKE, self.y + self.height),
                Theme::fade(edge, 0.9),
            ));
        }
    }
}

/// A line number, with a little more breathing room on its right.
#[allow(clippy::too_many_arguments)]
fn paint_number(
    numbers: &mut HashMap<(u32, u8), Box<ShapedLine>>,
    no: u32,
    kind: Kind,
    right_edge: f32,
    y: f32,
    metrics: &Metrics,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) {
    let (tone, color) = match kind {
        Kind::Context => (0, theme.text3),
        Kind::Added => (1, theme.add_fg),
        Kind::Removed => (2, theme.del_fg),
    };
    let line = numbers.entry((no, tone)).or_insert_with(|| {
        Box::new(label(
            no.to_string(),
            &metrics.code,
            metrics.size - 1.,
            color,
            window,
        ))
    });
    let x = right_edge - (metrics.ch_xs * 0.65).ceil() - f32::from(line.width);
    line.paint(
        point(px(x), px(y)),
        px(crate::diff::model::line_height(metrics.size)),
        TextAlign::Left,
        None,
        window,
        cx,
    )
    .ok();
}

fn paint_sign(
    kind: Kind,
    x: f32,
    y: f32,
    geo: &Geo,
    metrics: &Metrics,
    window: &mut Window,
    cx: &mut App,
) {
    let sign = match kind {
        Kind::Context => return,
        Kind::Added => &metrics.plus,
        Kind::Removed => &metrics.minus,
    };
    let x = x + (geo.signw - f32::from(sign.width)) / 2.;
    sign.paint(
        point(px(x), px(y)),
        px(crate::diff::model::line_height(metrics.size)),
        TextAlign::Left,
        None,
        window,
        cx,
    )
    .ok();
}

/// `text` cut to `room` points from its start, "…" standing in for what
/// went: a path keeps the end that names the file. `None` when nothing
/// but the ellipsis would fit.
fn elide_start(text: &str, room: f32, shape: &dyn Fn(&str) -> ShapedLine) -> Option<String> {
    let whole = shape(text);
    if f32::from(whole.width) <= room {
        return Some(text.to_owned());
    }
    let keep = room - f32::from(shape("…").width);
    if keep <= 0. {
        return None;
    }
    let mut cut = whole
        .index_for_x(whole.width - px(keep))
        .map_or(text.len(), |at| at + 1);
    while cut < text.len() && !text.is_char_boundary(cut) {
        cut += 1;
    }
    (cut < text.len()).then(|| format!("…{}", &text[cut..]))
}

/// `text` cut to `room` points at its end.
fn elide_end(text: &str, room: f32, shape: &dyn Fn(&str) -> ShapedLine) -> Option<String> {
    let whole = shape(text);
    if f32::from(whole.width) <= room {
        return Some(text.to_owned());
    }
    let keep = room - f32::from(shape("…").width);
    let mut cut = whole.index_for_x(px(keep.max(0.))).unwrap_or(0);
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    let kept = text[..cut].trim_end();
    (!kept.is_empty()).then(|| format!("{kept}…"))
}

/// Shorten the stem first, sharing the tree and file menu's extension
/// rules. At the smallest widths even the extension may have to give way.
fn elide_file_name(name: &str, room: f32, shape: &dyn Fn(&str) -> ShapedLine) -> Option<String> {
    let (stem, suffix) = crate::logic::text::file_name_parts(name);
    if !suffix.is_empty() {
        let spare = room - f32::from(shape(suffix).width);
        if let Some(stem) = elide_end(stem, spare, shape) {
            return Some(format!("{stem}{suffix}"));
        }
    }
    elide_end(name, room, shape)
}

/// One file header: the collapse chevron, the file's icon, its path, what
/// came, went or moved, where a rename came from, the conflict mark, the
/// counts and diffstat and — on a conflicted file — the Resolve button.
struct HeaderPaint<'a> {
    file: &'a FileModel,
    index: usize,
    y: f32,
    collapsed: bool,
    active: bool,
    hover: bool,
    /// The find query matched this file's path; `true` for the current
    /// match.
    path_hit: Option<bool>,
    controls_left: Option<f32>,
}

impl HeaderPaint<'_> {
    /// Paint the header; true when its path did not fit whole.
    fn paint(
        &self,
        geo: &Geo,
        metrics: &Metrics,
        theme: &Theme,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        let (file, y) = (self.file, self.y);
        let height = HEADER_H - 1.;
        let fill_color = if self.hover {
            Theme::blend(theme.text1, 0.055, theme.file_head)
        } else if self.active {
            Theme::blend(theme.accent, 0.07, theme.file_head)
        } else {
            theme.file_head
        };
        window.paint_quad(fill(rect(geo.left, y, geo.right, y + height), fill_color));
        window.paint_quad(fill(
            rect(geo.left, y + height, geo.right, y + HEADER_H),
            theme.border2,
        ));
        if self.index > 0 {
            window.paint_quad(fill(rect(geo.left, y, geo.right, y + 1.), theme.border1));
        }
        if self.active {
            window.paint_quad(fill(
                rect(geo.left, y, geo.left + 2., y + height),
                theme.accent,
            ));
        }
        let at = |x: f32| point(px(x), px(y));
        let medium = Font {
            weight: FontWeight::MEDIUM,
            ..metrics.ui.clone()
        };

        let mut right = self
            .controls_left
            .map_or(geo.right - THUMB_ZONE - 4., |x| x - 10.);
        // The five-block diffstat closes the line, the counts to its left.
        let (added, removed) = file.counts().unwrap_or_default();
        let available = right - geo.left;
        if available >= 370. && added + removed > 0 {
            const BLOCK: f32 = 7.;
            const GAP: f32 = 1.5;
            let top = y + ((height - BLOCK) / 2.).round();
            right -= 5. * BLOCK + 4. * GAP;
            crate::ui::paint_stat(
                added,
                removed,
                point(px(right), px(top)),
                BLOCK,
                GAP,
                theme,
                window,
            );
            right -= 10.;
        }
        for (count, sign, color) in [(removed, "−", theme.del_fg), (added, "+", theme.add_fg)] {
            if count == 0 || available < 235. {
                continue;
            }
            let stat = label(format!("{sign}{count}"), &metrics.code, XS, color, window);
            right -= f32::from(stat.width);
            stat.paint(at(right), px(height), TextAlign::Left, None, window, cx)
                .ok();
            right -= 6.;
        }

        // The chevron: the whole left run of the header is the collapse
        // toggle.
        let mut x = geo.left + 10.;
        let chevron = if self.collapsed {
            IconName::ChevronRight
        } else {
            IconName::ChevronDown
        };
        let _ = window.paint_svg(
            rect(x, y + (height - 12.) / 2., x + 12., y + (height + 12.) / 2.),
            chevron.path(),
            None,
            TransformationMatrix::unit(),
            if self.hover {
                theme.text2
            } else {
                theme.text3
            },
            cx,
        );
        x += 12. + 6.;

        // The file's kind in its language's hue.
        let (glyph, hue) = crate::ui::file_glyph(&file.name);
        const GLYPH: f32 = 14.;
        let _ = window.paint_svg(
            rect(
                x,
                y + ((height - GLYPH) / 2.).round(),
                x + GLYPH,
                y + ((height - GLYPH) / 2.).round() + GLYPH,
            ),
            glyph.path(),
            None,
            TransformationMatrix::unit(),
            theme.file_hue(hue),
            cx,
        );
        x += GLYPH + 8.;

        // Directory quiet, file name carrying the weight. What came or went
        // says so in its side's hue; a modified file, the usual case,
        // carries no word.
        let gone = file.status == FileStatus::Removed;
        let system = window.text_system().clone();
        let shape_with = |font: Font, size: f32, color: Hsla, strike: bool| {
            let system = system.clone();
            move |text: &str| {
                let run = TextRun {
                    len: text.len(),
                    font: font.clone(),
                    color,
                    background_color: None,
                    underline: None,
                    strikethrough: strike.then_some(StrikethroughStyle {
                        thickness: px(1.),
                        color: Some(color),
                    }),
                };
                system.shape_line(text.to_owned().into(), px(size), &[run], None)
            }
        };
        let dir_shape = shape_with(metrics.code.clone(), SMALL, theme.text3, false);
        let name_shape = shape_with(
            Font {
                weight: FontWeight::MEDIUM,
                ..metrics.code.clone()
            },
            SMALL,
            if gone { theme.text2 } else { theme.text1 },
            gone,
        );
        let from_shape = shape_with(metrics.code.clone(), XS, theme.text3, false);
        let word = match file.status {
            FileStatus::Added => Some(("new file", theme.add_fg)),
            FileStatus::Removed => Some(("deleted", theme.del_fg)),
            FileStatus::Renamed => Some(("renamed", theme.accent_strong)),
            FileStatus::Copied => Some(("copied", theme.accent_strong)),
            FileStatus::Modified => None,
        }
        .filter(|_| available >= 245. || !file.has_conflict)
        .map(|(word, hue)| label(word, &medium, XS, hue, window));
        let chip = file.has_conflict.then(|| {
            let chip = if file.regions > 1 {
                format!("{} conflicts", file.regions)
            } else {
                "conflict".to_owned()
            };
            label(chip, &medium, XS, theme.danger, window)
        });
        let width = |line: &ShapedLine| f32::from(line.width);
        let fixed = word.as_ref().map_or(0., |word| width(word) + 6.)
            + chip.as_ref().map_or(0., |chip| width(chip) + 8.);

        // Fit the run into what the right end leaves. What gives way, in
        // turn: where a rename came from, then the directory, then the
        // name itself, each cut where it says least.
        let room = right - 12. - x;
        let (mut dir, mut name) = (file.dir.to_string(), Some(file.name.to_string()));
        let mut from = file.renamed_from.as_ref().map(|from| from.to_string());
        let need = |dir: &str, name: &Option<String>, from: &Option<String>| {
            width(&dir_shape(dir))
                + name.as_deref().map_or(0., |name| width(&name_shape(name)))
                + 10.
                + fixed
                + from
                    .as_deref()
                    .map_or(0., |from| width(&from_shape(&format!("from {from}"))) + 8.)
        };
        let clipped = need(&dir, &name, &from) > room;
        if clipped {
            if let Some(whole) = from.take() {
                let spare = room - need(&dir, &name, &None) - 8.;
                let prefix = width(&from_shape("from "));
                from = elide_start(&whole, spare - prefix, &from_shape)
                    .filter(|kept| kept.chars().count() > 4);
            }
            if need(&dir, &name, &from) > room {
                let spare = room - need("", &name, &from);
                dir = elide_start(&dir, spare, &dir_shape).unwrap_or_default();
            }
            if need(&dir, &name, &from) > room {
                let spare = room - need(&dir, &None, &from);
                name = elide_file_name(&file.name, spare, &name_shape);
            }
        }

        let dir = (!dir.is_empty()).then(|| dir_shape(&dir));
        let name = name.map(|name| name_shape(&name));
        if let Some(dir) = &dir {
            dir.paint(at(x), px(height), TextAlign::Left, None, window, cx)
                .ok();
            x += width(dir);
        }
        if let Some(name) = &name {
            if let Some(current) = self.path_hit {
                // The header when the file's path matched the query;
                // stronger while it is the current match.
                window.paint_quad(quad(
                    rect(x - 2., y + 6., x + width(name) + 2., y + height - 6.),
                    px(3.),
                    Theme::fade(theme.warn, if current { 0.55 } else { 0.28 }),
                    px(0.),
                    gpui::transparent_black(),
                    BorderStyle::default(),
                ));
            }
            name.paint(at(x), px(height), TextAlign::Left, None, window, cx)
                .ok();
            x += width(name);
        }
        x += 10.;
        if let Some(word) = &word {
            word.paint(at(x), px(height), TextAlign::Left, None, window, cx)
                .ok();
            x += width(word) + 6.;
        }
        if let Some(from) = from {
            let from = from_shape(&format!("from {from}"));
            from.paint(at(x), px(height), TextAlign::Left, None, window, cx)
                .ok();
            x += width(&from) + 8.;
        }
        if let Some(chip) = &chip {
            chip.paint(at(x), px(height), TextAlign::Left, None, window, cx)
                .ok();
        }
        clipped
    }
}

/// The element that hands the viewport to `DiffSurface::paint` and routes
/// window mouse events back to the view.
struct DiffElement {
    view: Entity<DiffSurface>,
}

impl Element for DiffElement {
    type RequestLayoutState = ();
    /// The whole surface, and the strip at its right edge that belongs to
    /// the scroll thumb.
    type PrepaintState = (Hitbox, Hitbox, Controls);

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style {
            flex_grow: 1.,
            flex_shrink: 1.,
            flex_basis: px(0.).into(),
            ..Style::default()
        };
        style.min_size.height = px(0.).into();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let tip = self
            .view
            .read(cx)
            .tip
            .as_ref()
            .and_then(|tip| tip.shown.clone());
        if let Some((view, at)) = tip {
            window.set_tooltip(AnyTooltip {
                view,
                mouse_position: at,
                check_visible_and_update: std::rc::Rc::new(|_, _, _| true),
            });
        }
        let surface = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let mut strip = bounds;
        strip.origin.x = bounds.right() - px(THUMB_ZONE);
        strip.size.width = px(THUMB_ZONE);
        let strip = window.insert_hitbox(strip, HitboxBehavior::Normal);
        let controls = window.with_content_mask(Some(ContentMask { bounds }), |window| {
            self.view.update(cx, |view, cx| view.controls(bounds, window, cx))
        });
        (surface, strip, controls)
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        (surface, strip, controls): &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.view
            .update(cx, |view, cx| view.paint(bounds, controls, window, cx));

        // The later request wins where both are hovered: text cursor over
        // the code, arrow over headers and the thumb strip.
        let view = self.view.read(cx);
        let on_pan_thumb = view.pan_hover || matches!(view.drag, Drag::Pan(_));
        window.set_cursor_style(
            if view.header_hover.is_some()
                || view
                    .gap_at(
                        window.mouse_position().x.into(),
                        window.mouse_position().y.into(),
                    )
                    .is_some()
            {
                CursorStyle::PointingHand
            } else if on_pan_thumb {
                CursorStyle::Arrow
            } else {
                CursorStyle::IBeam
            },
            surface,
        );
        window.set_cursor_style(CursorStyle::Arrow, strip);

        let view = self.view.clone();
        let hitbox = surface.clone();
        window.on_mouse_event(move |event: &ScrollEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble && hitbox.should_handle_scroll(window) {
                view.update(cx, |view, cx| view.on_scroll(event, cx));
            }
        });
        let view = self.view.clone();
        let hitbox = surface.clone();
        window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx| {
            if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {
                return;
            }
            match event.button {
                MouseButton::Left => {
                    view.update(cx, |view, cx| view.on_mouse_down(event, window, cx))
                }
                MouseButton::Right => {
                    view.update(cx, |view, cx| view.on_context(event, window, cx))
                }
                _ => {}
            }
        });
        // Moves and releases are taken window-wide so a drag keeps working
        // after it leaves the surface.
        let view = self.view.clone();
        let hitbox = surface.clone();
        window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx| {
            if phase == DispatchPhase::Bubble {
                let inside = hitbox.is_hovered(window);
                view.update(cx, |view, cx| view.on_mouse_move(event, inside, window, cx));
            }
        });
        let view = self.view.clone();
        window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
            if phase == DispatchPhase::Bubble && event.button == MouseButton::Left {
                view.update(cx, |view, cx| view.on_mouse_up(event, cx));
            }
        });
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for control in &mut controls.elements {
                control.paint(window, cx);
            }
        });
    }
}

impl Render for DiffSurface {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Copy is on offer only while there is something to copy: the
        // menu bar greys Edit ▸ Copy out otherwise, as it does for a field.
        let selected = self.selection.is_some_and(|s| s.anchor != s.head);
        // With the keys on it from the keyboard, the document wears the
        // ring around its edge, over what it paints.
        let ringed = crate::ui::keyboard_on(&self.focus, window);
        let accent = crate::theme::theme(cx).accent;
        gpui::div()
            .id("diff-surface")
            .role(gpui::Role::Document)
            .aria_label(format!(
                "Diff, {}",
                crate::logic::text::counted(self.doc.files.len(), "file")
            ))
            // Space on a focused checkbox presses it instead of paging.
            .key_context(if self.focus.is_focused(window) {
                "DiffSurface"
            } else {
                "DiffControls"
            })
            .track_focus(&self.focus)
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .when(selected, |el| el.on_action(cx.listener(Self::copy)))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::page_down))
            .on_action(cx.listener(Self::page_up))
            .on_action(cx.listener(Self::scroll_top))
            .on_action(cx.listener(Self::scroll_bottom))
            .on_key_down(cx.listener(Self::region_key))
            .on_action(cx.listener(|s, _: &NextFile, _, cx| s.jump(false, true, cx)))
            .on_action(cx.listener(|s, _: &PrevFile, _, cx| s.jump(false, false, cx)))
            .on_action(cx.listener(|s, _: &NextHunk, _, cx| s.jump(true, true, cx)))
            .on_action(cx.listener(|s, _: &PrevHunk, _, cx| s.jump(true, false, cx)))
            .on_action(cx.listener(|s, _: &FollowMove, _, cx| s.follow_move(cx)))
            .child(DiffElement { view: cx.entity() })
            .when(ringed, |el| {
                el.child(
                    gpui::div()
                        .absolute()
                        .inset_0()
                        .border_2()
                        .border_color(accent),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_at_takes_the_identifier_under_the_cursor() {
        let text = "let snake_case = foo(bar);";
        assert_eq!(word_at(text, 6), (4, 14));
        assert_eq!(word_at(text, 4), (4, 14));
        // At a word's trailing edge, still that word.
        assert_eq!(word_at(text, 20), (17, 20));
        // On punctuation, the single character.
        assert_eq!(word_at(text, 15), (15, 16));
        // Past the end, nothing.
        assert_eq!(word_at(text, text.len()), (text.len(), text.len()));
    }

    /// A diff of files whose lines are all added, each named by its path
    /// and, for a rename, where it came from.
    fn diff_of(files: &[(&str, Option<&str>, &[&str])]) -> jiji_core::snapshot::ChangeDiff {
        use jiji_core::snapshot::{
            ChangeDiff, DiffHunk, DiffLine, DiffLineKind, FileDiff, FileDiffContent,
        };
        let files = files
            .iter()
            .map(|(path, from, lines)| FileDiff {
                path: (*path).into(),
                status: if from.is_some() {
                    FileStatus::Renamed
                } else {
                    FileStatus::Added
                },
                renamed_from: from.map(str::to_owned),
                has_conflict: false,
                content: FileDiffContent::Text {
                    gaps: vec![],
                    hunks: vec![DiffHunk {
                        old_start: 0,
                        new_start: 1,
                        context: None,
                        lines: lines
                            .iter()
                            .map(|text| DiffLine::plain(DiffLineKind::Added, *text))
                            .collect(),
                    }],
                    truncated: false,
                },
            })
            .collect();
        ChangeDiff {
            id: "x".into(),
            from: None,
            files,
            truncated: false,
        }
    }

    pub(super) fn added_doc(path: &str, lines: &[&str]) -> DiffDoc {
        DiffDoc::build(&diff_of(&[(path, None, lines)]))
    }

    #[gpui::test]
    fn selection_cannot_move_onto_another_line_after_unfolding(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("diff-shift-selection");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let doc = Prepared::new(Arc::new(diff_of(&[
            ("a", None, &["target", "é"]),
            ("b", None, &["xy"]),
        ])));
        surface.update(cx, |s, cx| {
            s.set_doc(&doc, false, cx);
            for find in [false, true] {
                s.toggle_file(0, cx);
                let row = s.layout().row_of_line(1, 2).unwrap();
                s.selection = Some(Selection {
                    anchor: Pos { row, col: 0 },
                    head: Pos { row, col: 1 },
                    side: Side::Right,
                });
                assert_eq!(s.selected_text().as_deref(), Some("x"));
                if find {
                    s.set_find("target", cx);
                    s.reveal_match(cx);
                } else {
                    s.scroll_to_file(0, cx);
                }
                // The old row now holds é. Its first byte alone is invalid.
                assert_eq!(s.selected_text(), None);
            }
        });
    }

    #[gpui::test]
    fn clicking_an_empty_diff_does_not_start_a_selection(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("diff-empty-click");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        cx.run_until_parked();
        cx.simulate_click(point(px(100.), px(100.)), gpui::Modifiers::none());
        surface.read_with(cx, |s, _| assert!(s.selection.is_none()));
    }

    #[gpui::test]
    fn find_survives_a_shorter_page_and_switching_changes(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("find-switch");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let mut lines = vec!["other"; 61];
        lines[60] = "found";
        let long = Prepared::new(Arc::new(diff_of(&[("old.rs", None, &lines)])));
        let short = Prepared::new(Arc::new(diff_of(&[("new.rs", None, &["found"])])));
        surface.update(cx, |s, cx| {
            s.set_doc(&long, false, cx);
            assert_eq!(s.set_find("found", cx), 1);
            s.set_doc(&short, false, cx);
            assert_eq!(s.find_position(), (0, 0));

            s.set_doc(&long, false, cx);
            s.set_find("found", cx);
            s.install_page(&short, cx);
            assert_eq!(s.find_position(), (0, 1));
            assert_eq!(s.find.get(&s.doc, 0).unwrap().line, Some((0, 0..5)));
        });
    }

    #[gpui::test]
    fn a_note_jump_opens_the_file_at_the_exact_source_line(cx: &mut gpui::TestAppContext) {
        use jiji_core::review::{Anchor, File, Hunk, Note, NoteState, Side as Source, Status};
        use jiji_core::snapshot::SplitHunk;
        let dir = crate::testing::scratch("line-note");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let lines = vec!["added"; 180];
        let doc = Prepared::new(Arc::new(diff_of(&[("new.rs", None, &lines)])));
        let anchor = Anchor {
            hunk: 1,
            line: Some((Source::New, 110)),
        };
        let note = |id, state, resolved| Note {
            id,
            state,
            resolved,
            path: "new.rs".into(),
            anchor: Some(anchor.clone()),
            author: "human".into(),
            body: format!("Marker {id}"),
            commit_id: "v".into(),
        };
        let status = Status {
            commit_id: "v".into(),
            change_id: "x".into(),
            version: 3,
            files: vec![File {
                path: "new.rs".into(),
                owners: vec![],
                outdated: vec![],
                hunks: vec![Hunk {
                    number: 1,
                    owners: vec![],
                    range: SplitHunk {
                        old_start: 0,
                        old_lines: 0,
                        new_start: 1,
                        new_lines: 180,
                        lines: None,
                    },
                }],
            }],
            missing_paths: vec![],
            notes: vec![
                note(1, NoteState::Moved, false),
                note(2, NoteState::Stale, false),
                note(3, NoteState::Current, true),
            ],
        };
        cx.simulate_accessibility_activation();
        surface.update(cx, |s, cx| {
            s.set_doc(&doc, false, cx);
            s.set_review(Some(Rc::new(status)), cx);
            s.toggle_file(0, cx);
        });
        cx.run_until_parked();
        surface.update(cx, |s, cx| s.scroll_to_anchor(0, anchor, cx));
        cx.run_until_parked();
        let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
        assert!(tree.contains("Added 110, added") && !tree.contains("Added 1, added"));
        assert!(tree.contains("Show note from human: Marker 1"));
        assert!(!tree.contains("Marker 2") && !tree.contains("Marker 3"));
    }

    #[gpui::test]
    fn the_reader_gets_the_visible_file_and_its_lines(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("diff-spoken");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(true, cx));
        let mut lines = vec!["later"; 180];
        lines[0] = "hello";
        let minified = format!("{}very end", "界".repeat(2500));
        lines[1] = &minified;
        let doc = Prepared::new(Arc::new(diff_of(&[("new.rs", None, &lines)])));
        cx.simulate_accessibility_activation();
        surface.update(cx, |s, cx| s.set_doc(&doc, false, cx));
        let read = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            let tree = cx.update(|window, _| window.debug_a11y_tree_json().unwrap());
            assert!(tree.contains("new.rs"));
            tree
        };
        let tree = read(cx);
        assert!(tree.contains("Added 1, hello"));
        assert!(tree.contains("Click"));
        assert!(tree.contains("界…") && !tree.contains("very end"));
        surface.update(cx, |s, cx| s.scroll_to(f32::MAX, cx));
        let tree = read(cx);
        assert!(!tree.contains("hello") && tree.contains("Added 180, later"));
        surface.update(cx, |s, cx| s.toggle_file(0, cx));
        assert!(!read(cx).contains("later"));
    }

    #[gpui::test]
    fn wrapped_rows_survive_expanding_refreshing_picking_and_unfolding(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = crate::testing::scratch("diff-wrap-anchor");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(true, cx));
        let long = "wide text ".repeat(36);
        let mut diff = diff_of(&[]);
        let hunk = |at_line| {
            at(
                at_line,
                (0..80)
                    .map(|i| DiffLine::plain(DiffLineKind::Added, format!("{at_line}-{i} {long}")))
                    .collect(),
            )
        };
        let mut file = text("notes", vec![hunk(1), hunk(141)]);
        if let FileDiffContent::Text { gaps, .. } = &mut file.content {
            *gaps = vec![String::new(), "extra\n".repeat(60)];
        }
        diff.files.push(file);
        let doc = Prepared::new(Arc::new(diff));
        surface.update(cx, |s, cx| {
            s.set_text_layout(true, CODE_SIZE, cx);
            s.set_doc(&doc, false, cx);
        });
        cx.run_until_parked();
        let check = |s: &DiffSurface, _: &App| {
            let layout = s.layout();
            let row = layout.row_at(s.scroll_y);
            assert_eq!(layout.rows[row].cells().next().unwrap().no, 51);
            assert_eq!(s.scroll_y - layout.tops[row], 7.);
        };
        surface.update(cx, |s, cx| {
            assert!(!s.layout().breaks(50).is_empty());
            let row = s.layout().row_of_line(0, 50).unwrap();
            s.scroll_to(s.layout().tops[row] + 7., cx);
            s.expand(0, 1, 0, 60, cx);
        });
        cx.run_until_parked();
        surface.read_with(cx, |s, cx| {
            assert!(s.doc.lines.len() > 160);
            check(s, cx);
        });
        surface.update(cx, |s, cx| s.set_picks(Some(Rc::default()), cx));
        cx.run_until_parked();
        surface.read_with(cx, check);
        surface.update(cx, |s, cx| s.set_doc(&doc, true, cx));
        cx.run_until_parked();
        surface.read_with(cx, check);
        surface.update(cx, |s, cx| {
            s.toggle_file(0, cx);
            assert_eq!(s.set_find("141-50 ", cx), 1);
            s.reveal_match(cx);
        });
        cx.run_until_parked();
        surface.read_with(cx, |s, _| {
            let row = s.layout().row_of_line(0, 130).unwrap();
            let y = s.layout().tops[row] - s.scroll_y;
            assert!((0.0..s.geo.unwrap().height()).contains(&y));
        });
    }

    #[gpui::test]
    fn giant_line_opens_at_the_edit_and_hits_and_copies_source_columns(
        cx: &mut gpui::TestAppContext,
    ) {
        use jiji_core::snapshot::{
            DiffLineKind::{Added, Removed},
            FileDiffContent,
        };
        let dir = crate::testing::scratch("diff-minified");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let half = "a,".repeat(32_768);
        let old = format!("\t{half}3{half}last");
        let new = format!("\t{half}4{half}last");
        let changed = half.len() + 4; // displayed tab
        let mut diff = diff_of(&[("bundle.js", None, &[])]);
        diff.files[0].status = FileStatus::Modified;
        let FileDiffContent::Text { hunks, .. } = &mut diff.files[0].content else {
            unreachable!()
        };
        hunks[0].old_start = 1;
        hunks[0].lines =
            jiji_core::intraline::refine_lines(&[(Removed, old), (Added, new.clone())]);
        let doc = Prepared::new(Arc::new(diff));
        surface.update(cx, |s, cx| s.set_doc(&doc, false, cx));
        for split in [false, true] {
            surface.update(cx, |s, cx| s.set_split(split, cx));
            cx.run_until_parked();
            let at = surface.read_with(cx, |s, _| {
                let geo = s.geo.unwrap();
                let metrics = s.metrics.as_ref().unwrap();
                let width = s.code_width(&geo, 0);
                let pan = s.pan_of(0);
                assert!(pan > 1000.);
                let dx = changed as f32 * metrics.ch - pan;
                assert!(dx > 0. && dx < width);
                let row = s.layout().row_of_line(0, 1).unwrap();
                let start = if split { geo.right_code } else { geo.full_code };
                point(
                    px(start + CODE_PAD_L + dx),
                    px(geo.top + s.layout().tops[row] + 3.),
                )
            });
            cx.simulate_click(at, gpui::Modifiers::none());
            surface.update(cx, |s, _| {
                let mut selection = s.selection.unwrap();
                assert_eq!(selection.anchor.col, changed);
                selection.head.col += 1;
                s.selection = Some(selection);
                assert_eq!(s.selected_text().as_deref(), Some("4"));
            });
        }
        surface.update(cx, |s, cx| {
            s.set_pan(0, 0.);
            assert_eq!(s.pan_of(0), 0.);
            assert_eq!(s.set_find("last", cx), 2);
            s.reveal_match(cx);
            assert!(s.pan_of(0) > 0.);
            let line = &s.doc.lines[1];
            let (range, _) = shaping::visible_span(
                line,
                0..line.text.len(),
                s.pan_of(0),
                s.code_width(&s.geo.unwrap(), 0),
                s.metrics.as_ref().unwrap().ch,
            );
            assert!(range.len() <= 1024 && range.end == line.text.len());
            assert_eq!(line.source_slice(0..line.text.len()), new);
        });
        surface.update(cx, |s, cx| s.set_text_layout(true, CODE_SIZE, cx));
        for split in [true, false] {
            surface.update(cx, |s, cx| s.set_split(split, cx));
            cx.run_until_parked();
            surface.update(cx, |s, cx| {
                assert_eq!(s.set_find("4", cx), 1);
                s.reveal_match(cx);
            });
            cx.run_until_parked();
            let at = surface.read_with(cx, |s, _| {
                let geo = s.geo.unwrap();
                let layout = s.layout();
                let row = layout.row_of_line(0, 1).unwrap();
                let part = layout.breaks(1).part_at(changed);
                assert!(matches!(layout.breaks(1), Wraps::Fixed { .. }));
                let cut = layout.fragment(1, part, s.doc.lines[1].text.len());
                assert!(cut.contains(&changed));
                let x = (changed - cut.start) as f32 * s.metrics.as_ref().unwrap().ch;
                let y = layout.tops[row] + part as f32 * layout.line_h - s.scroll_y;
                assert!((HEADER_H..geo.height()).contains(&y));
                let start = if split { geo.right_code } else { geo.full_code };
                point(px(start + CODE_PAD_L + x), px(geo.top + y + 3.))
            });
            cx.simulate_click(at, gpui::Modifiers::none());
            surface.update(cx, |s, _| {
                let mut selection = s.selection.unwrap();
                assert_eq!(selection.anchor.col, changed);
                selection.head.col += 1;
                s.selection = Some(selection);
                assert_eq!(s.selected_text().as_deref(), Some("4"));
            });
            let width = if split { 900. } else { 1200. };
            cx.simulate_resize(gpui::size(px(width), px(650.)));
            cx.run_until_parked();
            surface.read_with(cx, |s, _| {
                let layout = s.layout();
                let row = layout.row_of_line(0, 1).unwrap();
                let part = layout.breaks(1).part_at(changed);
                let y = layout.tops[row] + part as f32 * layout.line_h - s.scroll_y;
                assert!(
                    (HEADER_H..s.geo.unwrap().height()).contains(&y),
                    "edit at {y}"
                );
            });
            surface.update(cx, |s, cx| s.scroll_to(0., cx));
            cx.simulate_resize(gpui::size(px(width - 120.), px(650.)));
            cx.run_until_parked();
            surface.read_with(cx, |s, _| assert_eq!(s.scroll_y, 0.));
        }
    }

    #[gpui::test]
    fn reaching_the_end_of_a_long_unicode_line_hits_the_displayed_source(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = crate::testing::scratch("diff-unicode-pan");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        cx.simulate_resize(gpui::size(px(900.), px(650.)));
        for body in ["日本語が分かります。", "👩‍💻👩‍👩‍👧‍👦 é東京 ", "ab🇨🇦cd"]
        {
            let text = format!("{} LAST", body.repeat(1_000));
            let first = text.len() - 4;
            let prepared = Prepared::new(Arc::new(diff_of(&[("log", None, &[&text])])));
            surface.update(cx, |s, cx| s.set_doc(&prepared, false, cx));
            cx.run_until_parked();
            surface.update(cx, |s, cx| {
                assert_eq!(s.set_find("last", cx), 1);
                s.reveal_match(cx);
            });
            cx.run_until_parked();
            let at = surface.read_with(cx, |s, _| {
                let geo = s.geo.unwrap();
                let row = s.layout().row_of_line(0, 0).unwrap();
                let line = &s.doc.lines[0];
                let ch = s.metrics.as_ref().unwrap().ch;
                assert_eq!(line.column(first as u32) + 4, line.cols);
                assert_eq!(s.pan_of(0), s.max_pan(0));
                let (span, _) = shaping::visible_span(
                    line,
                    0..text.len(),
                    s.pan_of(0),
                    s.code_width(&geo, 0),
                    ch,
                );
                assert!(span.len() < 2048 && span.end == text.len());
                point(
                    px(geo.right - CODE_PAD_R - 4. * ch),
                    px(geo.top + s.layout().tops[row] + 3.),
                )
            });
            cx.simulate_click(at, gpui::Modifiers::none());
            surface.update(cx, |s, _| {
                let mut selection = s.selection.unwrap();
                assert_eq!(selection.anchor.col, first);
                selection.head.col += 4;
                s.selection = Some(selection);
                assert_eq!(s.selected_text().as_deref(), Some("LAST"));
            });
        }
    }

    #[gpui::test]
    fn wrapping_generated_unicode_lines_never_tears_a_grapheme(cx: &mut gpui::TestAppContext) {
        use std::collections::HashSet;
        use unicode_segmentation::UnicodeSegmentation as _;
        let dir = crate::testing::scratch("diff-unicode-wrap");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let text = format!("{}é👩‍💻🍎🇨🇦始{}終", "A".repeat(8_191), "b".repeat(900));
        let prepared = Prepared::new(Arc::new(diff_of(&[("log", None, &[&text])])));
        surface.update(cx, |s, cx| {
            s.set_text_layout(true, CODE_SIZE, cx);
            s.set_doc(&prepared, false, cx);
        });
        cx.run_until_parked();
        let boundaries: HashSet<_> = text.grapheme_indices(true).map(|(i, _)| i).collect();
        surface.update(cx, |s, _| {
            let metrics = s.metrics.as_mut().unwrap();
            let line = &s.doc.lines[0];
            for count in [0.2, 1., 2., 17., 63., 64., 65., 127., 513.] {
                let cuts = shaping::long_wraps(line, count * metrics.ch, metrics);
                let mut previous = 0;
                for i in 0..cuts.len() {
                    let cut = cuts.get(i).unwrap();
                    assert!(
                        cut > previous && boundaries.contains(&cut),
                        "{count}: {previous}..{cut}"
                    );
                    previous = cut;
                }
                assert!(previous > 8192 && previous < text.len());
            }
        });
        let start = surface.read_with(cx, |s, _| {
            let geo = s.geo.unwrap();
            let row = s.layout().row_of_line(0, 0).unwrap();
            point(
                px(geo.full_code + CODE_PAD_L),
                px(geo.top + s.layout().tops[row] + 3.),
            )
        });
        cx.simulate_click(start, gpui::Modifiers::none());
        cx.simulate_keystrokes("cmd-a");
        surface.read_with(cx, |s, _| assert_eq!(s.selected_text(), Some(text)));
    }

    #[gpui::test]
    fn wrap_hits_and_copies_the_original_line(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("diff-wrap");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(true, cx));
        let long = format!("\t{}", "日本語 and 🌿 ".repeat(36));
        let doc = Prepared::new(Arc::new(diff_of(&[("a", None, &[&long, "short"])])));
        surface.update(cx, |s, cx| {
            s.set_text_layout(true, 19, cx);
            s.set_doc(&doc, false, cx);
        });
        cx.run_until_parked();
        let (at, cut) = surface.read_with(cx, |s, _| {
            let geo = s.geo.unwrap();
            let row = s.layout().row_of_line(0, 0).unwrap();
            let y = geo.top + s.layout().tops[row] + 1.5 * s.layout().line_h;
            (
                point(px(geo.full_code + CODE_PAD_L), px(y)),
                s.layout().breaks(0).get(0).unwrap(),
            )
        });
        cx.simulate_click(at, gpui::Modifiers::none());
        surface.read_with(cx, |s, _| assert_eq!(s.selection.unwrap().head.col, cut));
        cx.simulate_keystrokes("cmd-a");
        surface.update(cx, |s, cx| {
            assert_eq!(s.selected_text().unwrap(), format!("{long}\nshort"));
            s.set_text_layout(false, CODE_SIZE, cx);
            assert!(s.layout().breaks(0).is_empty());
            assert_eq!(s.selected_text().unwrap(), format!("{long}\nshort"));
        });
    }

    #[gpui::test]
    fn region_choices_follow_the_conflict_and_require_apply(cx: &mut gpui::TestAppContext) {
        use jiji_core::snapshot::{ConflictSection, ConflictSideDiff, FileDiffContent};
        let dir = crate::testing::scratch("diff-regions");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(true, cx));
        let prepare = |key: &str| {
            let mut diff = diff_of(&[("notes", None, &[])]);
            let side = ConflictSideDiff {
                label: None,
                lines: vec![],
            };
            let region = ConflictSection::Region {
                sides: vec![side; 2],
            };
            diff.files[0].has_conflict = true;
            diff.files[0].content = FileDiffContent::Conflict {
                revision: Some(key.into()),
                sections: vec![region; 2],
                truncated: false,
            };
            Prepared::new(Arc::new(diff))
        };
        surface.update(cx, |surface, cx| {
            surface.set_doc(&prepare("first"), false, cx);
            surface.toggle_file(0, cx);
            assert!(!surface.reveal_conflict("missing", cx));
            assert!(surface.reveal_conflict("notes", cx));
            assert_eq!(surface.region, Some((0, 0)));
            assert!(!surface.collapsed[0]);
            surface.set_resolve(
                Some(ResolveOffer {
                    external: false,
                    tool: None,
                    waiting: None,
                    disabled: false,
                }),
                cx,
            );
        });
        cx.run_until_parked();
        let mut events = cx.events(&surface);
        let at = surface.read_with(cx, |s, _| {
            let geo = s.geo.unwrap();
            point(px(geo.right - 32.), px(geo.top + HEADER_H + REGION_H / 2.))
        });
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.simulate_keystrokes("n 2");
        assert!(events.try_recv().is_err());
        surface.update(cx, |s, cx| s.set_doc(&prepare("first"), true, cx));
        cx.simulate_keystrokes("cmd-enter");
        assert_eq!(
            events.try_recv().unwrap(),
            DiffEvent::Resolve(
                0,
                vec![Some(RegionChoice::Base), Some(RegionChoice::Side(1))]
            )
        );
        surface.update(cx, |s, cx| s.set_doc(&prepare("changed"), true, cx));
        cx.simulate_keystrokes("cmd-enter");
        assert!(events.try_recv().is_err());
    }

    #[gpui::test]
    fn picking_in_split_view_uses_original_hunk_offsets(cx: &mut gpui::TestAppContext) {
        use DiffLineKind::*;
        let dir = crate::testing::scratch("diff-picks");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(true, cx));
        let mut diff = diff_of(&[]);
        let mut file = text(
            "notes",
            vec![
                at(1, vec![DiffLine::plain(Added, "first")]),
                at(
                    6,
                    vec![
                        DiffLine::plain(Context, "context"),
                        DiffLine::plain(Removed, "old"),
                        DiffLine::plain(Added, "new"),
                    ],
                ),
            ],
        );
        if let FileDiffContent::Text { gaps, .. } = &mut file.content {
            *gaps = vec![String::new(), "a\nb\nc\nd\n".into()];
        }
        diff.files.push(file);
        let doc = Prepared::expanded(Arc::new(diff), &Expansion::from([((0, 1), 4)]));
        surface.update(cx, |s, cx| {
            s.set_doc(&doc, false, cx);
            s.set_picks(Some(Rc::default()), cx);
        });
        cx.run_until_parked();
        let mut events = cx.events(&surface);
        let (geo, hunk, line) = surface.read_with(cx, |s, _| {
            let geo = s.geo.unwrap();
            let layout = s.layout();
            let h = layout
                .rows
                .iter()
                .position(|r| matches!(r, Row::PickHunk(1)))
                .unwrap();
            (
                geo,
                geo.top + layout.tops[h] + GAP_H / 2.,
                geo.top + layout.tops[h + 2] + layout.line_h / 2.,
            )
        });
        for (x, y, pick) in [
            (geo.left, hunk, Part::Hunk(1)),
            (geo.left, line, Part::Line(1, 1)),
            (geo.mid, line, Part::Line(1, 2)),
        ] {
            cx.simulate_click(point(px(x + 12.), px(y)), gpui::Modifiers::none());
            assert_eq!(events.try_recv().unwrap(), DiffEvent::Pick(0, pick));
        }
    }

    #[gpui::test]
    fn a_split_diff_click_only_targets_the_line_on_that_side(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("split-line-menu");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(true, cx));
        let mut diff = diff_of(&[("notes.txt", None, &["first", "second"])]);
        // An insertion in a modified file still has an empty left cell.
        diff.files[0].status = FileStatus::Modified;
        let prepared = Prepared::new(Arc::new(diff));
        surface.update(cx, |surface, cx| surface.set_doc(&prepared, false, cx));
        cx.run_until_parked();
        let mut events = cx.events(&surface);
        let (left, right, y) = surface.read_with(cx, |surface, _| {
            let geo = surface.geo.unwrap();
            let layout = surface.layout();
            let row = layout.row_of_line(0, 0).unwrap();
            (
                geo.left_code,
                geo.right_code,
                geo.top + layout.tops[row] + layout.line_h / 2.,
            )
        });
        for (x, line) in [(left, None), (right, Some((None, Some(1))))] {
            let at = point(px(x + CODE_PAD_L), px(y));
            cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::none());
            cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::none());
            let DiffEvent::Context { target, .. } = events.try_recv().unwrap() else {
                panic!("expected a diff context menu");
            };
            assert_eq!(target.path.as_deref(), Some("notes.txt"));
            assert_eq!(target.line(), line);
        }
    }

    #[gpui::test]
    fn file_jumps_traverse_the_last_page_even_when_it_cannot_scroll(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("last-page");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let diff = diff_of(&[
            ("one", None, &["alpha"]),
            ("two", None, &["bravo"]),
            ("three", None, &["charlie"]),
        ]);
        let doc = Prepared::new(Arc::new(diff));
        surface.update(cx, |s, cx| s.set_doc(&doc, false, cx));
        cx.run_until_parked();
        let selected = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            surface.read_with(cx, |s, _| {
                assert_eq!(s.scroll_y, 0.);
                s.active_file
            })
        };
        assert_eq!(selected(cx), 0);
        surface.update(cx, |s, cx| s.scroll_to_file(2, cx));
        assert_eq!(selected(cx), 2);
        surface.update(cx, |s, cx| s.set_split(true, cx));
        assert_eq!(selected(cx), 2);
        surface.update(cx, |s, cx| s.set_text_layout(true, 14, cx));
        assert_eq!(selected(cx), 2);
        surface.update(cx, |s, cx| s.set_doc(&doc, true, cx));
        assert_eq!(selected(cx), 2);
        for (forward, index) in [(false, 1), (false, 0), (true, 1), (true, 2)] {
            surface.update(cx, |s, cx| s.jump(false, forward, cx));
            assert_eq!(selected(cx), index);
        }
        surface.update(cx, |s, cx| {
            assert_eq!(s.set_find("bravo", cx), 1);
            s.reveal_match(cx);
        });
        assert_eq!(selected(cx), 1);
        surface.update(cx, |s, cx| s.scroll_to(0., cx));
        assert_eq!(selected(cx), 0);
    }

    #[gpui::test]
    fn switching_layouts_keeps_the_source_line_after_a_large_replacement(
        cx: &mut gpui::TestAppContext,
    ) {
        use DiffLineKind::*;
        let dir = crate::testing::scratch("same-source-line");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let mut diff = diff_of(&[]);
        let lines = [(Removed, 40), (Added, 40), (Context, 160)]
            .into_iter()
            .flat_map(|(kind, n)| (0..n).map(move |i| DiffLine::plain(kind, format!("line {i}"))))
            .collect();
        diff.files.push(text("a.rs", vec![at(1, lines)]));
        let doc = Prepared::new(Arc::new(diff));
        surface.update(cx, |s, cx| {
            s.set_doc(&doc, false, cx);
            let row = s.layout().row_of_line(0, 90).unwrap();
            s.scroll_to(s.layout().tops[row] + 4., cx);
        });
        cx.run_until_parked();
        for split in [true, false] {
            surface.update(cx, |s, cx| s.set_split(split, cx));
            cx.run_until_parked();
            surface.read_with(cx, |s, _| {
                let row = s.layout().row_of_line(0, 90).unwrap();
                assert_eq!(s.scroll_y, s.layout().tops[row] + 4.);
            });
        }
    }

    #[gpui::test]
    fn split_files_with_one_side_use_the_whole_width(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("split-wide");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(true, cx));
        cx.simulate_resize(gpui::size(px(900.), px(650.)));
        let long = "x".repeat(88);
        let mut diff = diff_of(&[("new", None, &[&long]), ("both", None, &[&long])]);
        diff.files[1].status = FileStatus::Modified;
        let mut removed = text(
            "old",
            vec![at(1, vec![DiffLine::plain(DiffLineKind::Removed, &long)])],
        );
        removed.status = FileStatus::Removed;
        diff.files.push(removed);
        let prepared = Prepared::new(Arc::new(diff));
        surface.update(cx, |s, cx| s.set_doc(&prepared, false, cx));
        cx.run_until_parked();
        let mut events = cx.events(&surface);
        for (file, line) in [(0, (None, Some(1))), (2, (Some(1), None))] {
            let (geo, y) = surface.read_with(cx, |s, _| {
                let geo = s.geo.unwrap();
                let layout = s.layout();
                let row = layout.row_of_line(file, file as u32).unwrap();
                assert_eq!(s.max_pan(file), 0.);
                assert!(s.max_pan(1) > 0.);
                (geo, geo.top + layout.tops[row] + layout.line_h / 2.)
            });
            for x in [geo.full_code + CODE_PAD_L, geo.mid + 30.] {
                let at = point(px(x), px(y));
                cx.simulate_mouse_down(at, MouseButton::Right, gpui::Modifiers::none());
                cx.simulate_mouse_up(at, MouseButton::Right, gpui::Modifiers::none());
                let DiffEvent::Context { target, .. } = events.try_recv().unwrap() else {
                    panic!("expected a line menu");
                };
                assert_eq!(target.file, Some(file));
                assert_eq!(target.line(), Some(line));
            }
        }
        surface.update(cx, |s, cx| s.set_text_layout(true, CODE_SIZE, cx));
        cx.run_until_parked();
        surface.read_with(cx, |s, _| {
            assert!(s.layout().breaks(0).is_empty());
            assert!(!s.layout().breaks(1).is_empty());
            assert!(s.layout().breaks(2).is_empty());
        });
    }

    #[gpui::test]
    fn a_cut_header_names_its_whole_path_on_hover(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("header-tip");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let long = format!("src/{}measure.ts", "a/deeply/nested/directory/".repeat(40));
        let diff = diff_of(&[
            (&long, Some("src/lib/rowHeight.ts"), &["one"]),
            ("b.rs", None, &["two"]),
        ]);
        let prepared = Prepared::new(Arc::new(diff));
        surface.update(cx, |surface, cx| surface.set_doc(&prepared, false, cx));
        cx.run_until_parked();
        let rest_on = |y: f32, cx: &mut gpui::VisualTestContext| {
            cx.simulate_mouse_move(point(px(240.), px(y)), None, gpui::Modifiers::none());
            cx.executor().advance_clock(crate::ui::tooltip::SHOW_DELAY);
            cx.run_until_parked();
        };
        let tip = |surface: &Entity<DiffSurface>, cx: &mut gpui::VisualTestContext| {
            surface.read_with(cx, |surface, _| {
                surface
                    .tip
                    .as_ref()
                    .map(|tip| (tip.file, tip.shown.is_some()))
            })
        };

        rest_on(HEADER_H / 2., cx);
        assert_eq!(tip(&surface, cx), Some((0, true)));
        // A path that fits says nothing more on hover.
        let second = surface.read_with(cx, |surface, _| surface.layout().file_top(1));
        rest_on(second + HEADER_H / 2., cx);
        assert_eq!(tip(&surface, cx), Some((1, false)));
        // A press takes the tooltip down.
        rest_on(HEADER_H / 2., cx);
        cx.simulate_mouse_down(
            point(px(240.), px(HEADER_H / 2.)),
            MouseButton::Left,
            gpui::Modifiers::none(),
        );
        assert_eq!(tip(&surface, cx), None);
    }

    fn find_in_doc(doc: &DiffDoc, query: &str) -> Vec<FindMatch> {
        let hits = Matches::new(doc, query);
        (0..hits.len()).map(|n| hits.get(doc, n).unwrap()).collect()
    }

    fn found_text<'a>(doc: &'a DiffDoc, found: &FindMatch) -> &'a str {
        let (line, range) = found.line.clone().expect("a line match");
        &doc.lines[line as usize].text[range.start as usize..range.end as usize]
    }

    #[test]
    fn find_takes_sigma_in_every_form_in_paths_and_lines() {
        let doc = added_doc("notes/ὀδυσσεύς.md", &["Ὀδυσσεύς · ΣΟΦΟΣ · σοφός"]);
        let found = find_in_doc(&doc, "σ");
        // The path, whose only sigma is final, then the line left to right.
        assert_eq!(
            found[0],
            FindMatch {
                file: 0,
                line: None
            }
        );
        let hits: Vec<&str> = found[1..].iter().map(|m| found_text(&doc, m)).collect();
        assert_eq!(hits, ["σ", "σ", "ς", "Σ", "Σ", "σ", "ς"]);
        // Offsets are the painted line's bytes: Ὀ is three, δ and υ two.
        assert_eq!(found[1].line.clone().unwrap().1, 7..9);
        assert_eq!(find_in_doc(&doc, "Σ"), found);
        assert_eq!(find_in_doc(&doc, "ς"), found);
        assert_eq!(find_in_doc(&doc, "ΣΟΦ").len(), 2);
    }

    #[test]
    fn find_folds_only_what_the_old_find_bar_folded() {
        let doc = added_doc("a.md", &["Straße · \u{17F} · \u{212A} · \u{130}"]);
        // ß is not "ss", the long s is not s, the Kelvin sign is not k, and
        // dotted İ is not i: each would take an ASCII letter for another.
        assert!(find_in_doc(&doc, "ss").is_empty());
        assert_eq!(find_in_doc(&doc, "s").len(), 1);
        assert!(find_in_doc(&doc, "k").is_empty());
        assert!(find_in_doc(&doc, "i").is_empty());
        let hits: Vec<&str> = find_in_doc(&doc, "STRASSE")
            .iter()
            .map(|m| found_text(&doc, m))
            .collect();
        assert!(hits.is_empty(), "{hits:?}");
        assert_eq!(find_in_doc(&doc, "straße").len(), 1);
        assert!(find_in_doc(&doc, "").is_empty());
    }

    #[gpui::test]
    fn an_animation_asks_for_frames_only_while_it_is_on_screen(cx: &mut gpui::TestAppContext) {
        use base64::Engine as _;
        use jiji_core::snapshot::{FileDiff, FileDiffContent, ImageContent};
        let dir = crate::testing::scratch("animation-frames");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let gif = include_bytes!("fixtures/anim.gif");
        let lines: Vec<String> = (0..400).map(|n| format!("line {n}")).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        let mut diff = diff_of(&[("notes.txt", None, &lines)]);
        diff.files.insert(
            0,
            FileDiff {
                path: "spinner.gif".into(),
                status: FileStatus::Added,
                renamed_from: None,
                has_conflict: false,
                content: FileDiffContent::Image {
                    old: None,
                    new: Some(ImageContent {
                        mime: "image/gif".into(),
                        size: gif.len() as u64,
                        data: Some(base64::engine::general_purpose::STANDARD.encode(gif)),
                    }),
                },
            },
        );
        let prepared = Prepared::new(Arc::new(diff));
        surface.update(cx, |surface, cx| surface.set_doc(&prepared, false, cx));
        cx.run_until_parked();
        let animating = |surface: &Entity<DiffSurface>, cx: &mut gpui::VisualTestContext| {
            surface.read_with(cx, |surface, _| surface.animating.is_some())
        };
        assert!(animating(&surface, cx), "the two-frame GIF is on screen");

        // Scrolled out of view, it costs nothing until it is back.
        surface.update(cx, |surface, cx| surface.scroll_to(f32::MAX, cx));
        cx.run_until_parked();
        assert!(!animating(&surface, cx));
        surface.update(cx, |surface, cx| surface.scroll_to(0., cx));
        cx.run_until_parked();
        assert!(animating(&surface, cx));
    }

    #[test]
    fn selection_orders_its_ends() {
        let selection = Selection {
            anchor: Pos { row: 4, col: 2 },
            head: Pos { row: 1, col: 9 },
            side: Side::Right,
        };
        assert_eq!(
            selection.ordered(),
            (Pos { row: 1, col: 9 }, Pos { row: 4, col: 2 })
        );
    }

    // ── Ported from the Tauri app's find.test.ts ──

    use jiji_core::snapshot::{
        ChangeDiff, DiffHunk, DiffLine, DiffLineKind, FileDiff, FileDiffContent,
    };

    fn text(path: &str, hunks: Vec<DiffHunk>) -> FileDiff {
        FileDiff {
            path: path.into(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: false,
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks,
                truncated: false,
            },
        }
    }

    fn at(start: u32, lines: Vec<DiffLine>) -> DiffHunk {
        DiffHunk {
            old_start: start,
            new_start: start,
            context: None,
            lines,
        }
    }

    fn doc_of(files: Vec<FileDiff>) -> DiffDoc {
        DiffDoc::build(&ChangeDiff {
            id: "x".into(),
            from: None,
            files,
            truncated: false,
        })
    }

    /// `src/alpha.ts` with two needles on its removed line, and
    /// `docs/needle.md`, whose name is the only needle.
    pub(super) fn needles() -> DiffDoc {
        use DiffLineKind::*;
        doc_of(vec![
            text(
                "src/alpha.ts",
                vec![at(
                    1,
                    vec![
                        DiffLine::plain(Context, "const alpha = 1;"),
                        DiffLine::plain(Removed, "needle here, needle there"),
                        DiffLine::plain(Added, "nothing"),
                    ],
                )],
            ),
            text(
                "docs/needle.md",
                vec![at(1, vec![DiffLine::plain(Added, "plain text")])],
            ),
        ])
    }

    #[test]
    fn find_reads_lines_and_paths_in_order_whatever_their_case() {
        let doc = needles();
        let found = find_in_doc(&doc, "NEEDLE");
        let line = doc.files[0].lines.start + 1;
        let index = Matches::new(&doc, "NEEDLE");
        assert_eq!(index.in_file(0), 0..2);
        assert_eq!(index.header(0), None);
        assert_eq!(index.in_file(1), 2..3);
        assert_eq!(index.header(1), Some(2));
        assert_eq!(
            index.rows().collect::<Vec<_>>(),
            [(0, Some(line)), (1, None)]
        );
        assert_eq!(
            found,
            [
                FindMatch {
                    file: 0,
                    line: Some((line, 0..6))
                },
                FindMatch {
                    file: 0,
                    line: Some((line, 13..19))
                },
                FindMatch {
                    file: 1,
                    line: None
                },
            ]
        );
        assert!(find_in_doc(&doc, "").is_empty());
    }

    #[test]
    fn find_takes_its_query_literally() {
        let doc = doc_of(vec![text(
            "a.ts",
            vec![at(
                1,
                vec![DiffLine::plain(DiffLineKind::Added, "value = a+b (sum)")],
            )],
        )]);
        assert_eq!(find_in_doc(&doc, "a+b (sum").len(), 1);
        assert!(find_in_doc(&doc, ".*").is_empty());
    }

    #[test]
    fn find_knows_a_rename_by_its_old_path_and_a_binary_by_its_name() {
        let renamed = FileDiff {
            status: FileStatus::Renamed,
            renamed_from: Some("src/old-needle.ts".into()),
            ..text("src/new-name.ts", vec![])
        };
        assert_eq!(
            find_in_doc(&doc_of(vec![renamed]), "needle"),
            [FindMatch {
                file: 0,
                line: None
            }]
        );
        let binary = FileDiff {
            content: FileDiffContent::Binary {
                old_size: Some(1),
                new_size: Some(2),
            },
            ..text("assets/logo.png", vec![])
        };
        let doc = doc_of(vec![binary]);
        assert_eq!(find_in_doc(&doc, "logo").len(), 1);
        assert!(find_in_doc(&doc, "zzz").is_empty());
    }

    #[gpui::test]
    fn one_match_is_current_and_stepping_wraps_round(cx: &mut gpui::TestAppContext) {
        let dir = crate::testing::scratch("find-current");
        let _model = crate::testing::install(&dir, cx);
        let (surface, cx) = cx.add_window_view(|_, cx| DiffSurface::new(false, cx));
        let prepared = Prepared::new(Arc::new(ChangeDiff {
            id: "x".into(),
            from: None,
            files: vec![
                text(
                    "src/alpha.ts",
                    vec![at(
                        1,
                        vec![
                            DiffLine::plain(DiffLineKind::Context, "const alpha = 1;"),
                            DiffLine::plain(DiffLineKind::Removed, "needle here, needle there"),
                        ],
                    )],
                ),
                text("docs/needle.md", vec![]),
            ],
            truncated: false,
        }));
        surface.update(cx, |surface, cx| {
            surface.set_doc(&prepared, false, cx);
            assert_eq!(surface.set_find("needle", cx), 3);
            assert_eq!(surface.find_position(), (0, 3));
            surface.find_step(1, cx);
            assert_eq!(surface.find_position(), (1, 3));
            surface.find_step(1, cx);
            surface.find_step(1, cx);
            assert_eq!(surface.find_position(), (0, 3));
            surface.find_step(-1, cx);
            assert_eq!(surface.find_position(), (2, 3));
            // A new query starts over at its first match.
            surface.set_find("there", cx);
            assert_eq!(surface.find_position(), (0, 1));
        });
    }

    #[test]
    fn a_line_is_found_on_its_row_in_either_layout_and_gaps_are_taller() {
        use crate::diff::model::{GAP_H, LINE_H};
        use DiffLineKind::*;
        let doc = doc_of(vec![text(
            "a.rs",
            vec![
                at(
                    1,
                    vec![DiffLine::plain(Context, "a"), DiffLine::plain(Added, "b")],
                ),
                at(
                    10,
                    vec![
                        DiffLine::plain(Context, "c"),
                        DiffLine::plain(Removed, "target"),
                    ],
                ),
            ],
        )]);
        let target = doc.files[0].lines.start + 3;
        let unified = doc.unified.row_of_line(0, target).unwrap();
        assert!(matches!(doc.unified.rows[unified], Row::Line { line, .. } if line == target));
        let split = doc.split.row_of_line(0, target).unwrap();
        assert!(matches!(
            doc.split.rows[split],
            Row::Split { left: Some(cell), .. } if cell.line == target
        ));
        // A seam leaves room for its expand button, without costing two rows.
        let gap = doc
            .unified
            .rows
            .iter()
            .position(|row| matches!(row, Row::Gap { .. }))
            .unwrap();
        let height = doc.unified.tops[gap + 1] - doc.unified.tops[gap];
        assert_eq!(height, GAP_H);
        assert!(height > LINE_H && height < 2. * LINE_H);
    }
}
