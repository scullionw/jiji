//! Row model for the continuous multi-file diff: a Rust port of the pure
//! shaping logic in `src/lib/components/diff/diff.ts` (line numbering, hunk
//! gaps, similarity-paired split rows), flattened into one row list per
//! layout.
//!
//! A prefix sum of visual heights locates the first visible row by binary
//! search. Soft wraps change those heights, never the source row indices.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::{Arc, OnceLock};

use futures::future::{FutureExt as _, Shared};
use gpui::{BackgroundExecutor, SharedString, Task};
use jiji_core::snapshot::{
    ChangeDiff, ConflictSection, DiffLine, DiffLineKind, FileDiff, FileDiffContent,
    FileStatus,
};

use crate::diff::highlight::{lang_for_path, HighlightJob, Mark};
use crate::diff::page::Page;
use crate::diff::picture::{format_for, Picture, Undrawable};
use crate::logic::tree::{indexed_tree, TreeFile, TreeRow};

pub type LineId = u32;
/// (file, hunk or conflict section) → lines revealed from its gap.
pub type Expansion = HashMap<(usize, usize), u32>;

pub const CODE_SIZE: u8 = 12;
/// Code, line numbers and diff signs share a baseline at every zoom.
pub const fn line_height(size: f32) -> f32 {
    size * 1.5 - 1.
}
pub const LINE_H: f32 = line_height(CODE_SIZE as f32);
/// Enough for the context controls and split checkboxes.
pub const GAP_H: f32 = 22.;
pub const HEADER_H: f32 = 27.;
pub const NOTE_H: f32 = 34.;
/// An image comparison: the picture boxes, their captions and padding.
pub const IMAGE_H: f32 = 300.;
/// The tallest a picture draws inside its box.
pub const IMAGE_MAX_H: f32 = 220.;
pub const REGION_H: f32 = 26.;
pub const SIDE_H: f32 = 22.;
/// `.lines { padding: 2px 0 }`.
pub const PAD_H: f32 = 2.;
const TAB: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Context,
    Removed,
    Added,
}

impl From<DiffLineKind> for Kind {
    fn from(kind: DiffLineKind) -> Self {
        match kind {
            DiffLineKind::Context => Kind::Context,
            DiffLineKind::Removed => Kind::Removed,
            DiffLineKind::Added => Kind::Added,
        }
    }
}

/// One line of diff text, stored once and shared by both layouts.
pub struct Line {
    /// What is painted: tabs expanded to 4-column stops, control characters
    /// blanked. Byte offsets everywhere (marks, selection) index this.
    pub text: SharedString,
    /// The original text, kept only when it differs from `text`, so copying
    /// returns what is actually in the file.
    source: Option<Box<str>>,
    /// Intraline emphasis ranges. Empty unless the line mixes changed and
    /// unchanged segments: a wholly added/removed line stays a flat tint.
    pub changed: Vec<Range<u32>>,
    pub cols: u32,
    pub(super) columns: Option<Box<super::columns::Columns>>,
}

impl Line {
    fn new(line: &DiffLine) -> Self {
        let intraline =
            line.segments.iter().any(|s| s.changed) && line.segments.iter().any(|s| !s.changed);
        let mut text = String::with_capacity(line.segments.iter().map(|s| s.text.len()).sum());
        let mut col = 0usize;
        let mut rewritten = false;
        let mut changed: Vec<Range<u32>> = Vec::new();
        for segment in &line.segments {
            let start = text.len();
            let mut tail = segment.text.as_str();
            while !tail.is_empty() {
                // A minified line may be several MiB. A reduction over
                // printable ASCII vectorizes and lets us copy whole blocks.
                // One tab or emoji costs a scalar scan of its block only.
                let (block, rest) = tail.split_at(tail.floor_char_boundary(1024));
                tail = rest;
                if block.len() >= 64
                    && !block
                        .bytes()
                        .fold(false, |special, b| special | !(b' '..=b'~').contains(&b))
                {
                    text.push_str(block);
                    col += block.len();
                    continue;
                }
                for ch in block.chars() {
                    if ch == '\t' {
                        let width = TAB - col % TAB;
                        text.extend(std::iter::repeat_n(' ', width));
                        col += width;
                        rewritten = true;
                    } else if ch.is_control() {
                        text.push(' ');
                        col += 1;
                        rewritten = true;
                    } else {
                        text.push(ch);
                        col += 1;
                    }
                }
            }
            if intraline && segment.changed && text.len() > start {
                let range = start as u32..text.len() as u32;
                match changed.last_mut() {
                    Some(last) if last.end == range.start => last.end = range.end,
                    _ => changed.push(range),
                }
            }
        }
        let source = rewritten.then(|| {
            line.segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>()
                .into_boxed_str()
        });
        let (cols, columns) = super::columns::measure(&text, col);
        Self {
            text: text.into(),
            source,
            changed,
            cols,
            columns,
        }
    }

    /// The file's own text for a range of the painted text.
    /// The whole line as it is in the file (tabs intact).
    pub fn source_text(&self) -> &str {
        match &self.source {
            Some(source) => source,
            None => &self.text,
        }
    }

    pub fn source_slice(&self, range: Range<usize>) -> Cow<'_, str> {
        match &self.source {
            None => Cow::Borrowed(&self.text[range]),
            Some(source) => {
                let start = display_to_source(source, range.start);
                let end = display_to_source(source, range.end);
                Cow::Borrowed(&source[start..end.max(start)])
            }
        }
    }
}

/// Maps a byte offset in the painted text back to the original, replaying
/// the tab expansion.
fn display_to_source(source: &str, display: usize) -> usize {
    let mut shown = 0;
    let mut col = 0;
    for (index, ch) in source.char_indices() {
        if shown >= display {
            return index;
        }
        if ch == '\t' {
            let width = TAB - col % TAB;
            shown += width;
            col += width;
        } else {
            shown += if ch.is_control() { 1 } else { ch.len_utf8() };
            col += 1;
        }
    }
    source.len()
}

#[derive(Clone, Copy)]
pub struct Cell {
    pub line: LineId,
    pub no: u32,
    pub kind: Kind,
}

#[derive(Clone)]
pub enum Row {
    FileHeader {
        file: u32,
    },
    Pad,
    PickHunk(usize),
    /// The seam between hunks: how many unchanged lines were skipped, and
    /// the declaration enclosing the hunk below.
    Gap {
        skipped: u32,
        /// The gap's index within the file and the number already shown.
        expand: Option<(usize, u32)>,
        context: Option<SharedString>,
    },
    /// A full-width line. One-sided files and conflicts use the whole
    /// surface even when modified files are shown side by side.
    Line {
        line: LineId,
        kind: Kind,
        old_no: Option<u32>,
        new_no: Option<u32>,
    },
    /// One aligned side-by-side row. A missing side is "nothing here".
    Split {
        left: Option<Cell>,
        right: Option<Cell>,
    },
    Note {
        text: SharedString,
        danger: bool,
    },
    /// An image file's two sides as pictures, in one tall row.
    Image {
        file: u32,
    },
    /// The heading of one conflict region, or of one side within it.
    Region {
        text: SharedString,
        /// A side's caption ("vs base", its label); `None` on the region's
        /// own heading.
        side: Option<(usize, SharedString)>,
        index: usize,
        sides: usize,
    },
}

impl Row {
    /// Each source line once. Split context uses the new line number,
    /// like unified context. Conflict lines have no number (zero).
    pub fn cells(&self) -> impl Iterator<Item = Cell> {
        match self {
            Self::Line {
                line,
                kind,
                old_no,
                new_no,
            } => [
                Some(Cell {
                    line: *line,
                    kind: *kind,
                    no: new_no.or(*old_no).unwrap_or(0),
                }),
                None,
            ],
            Self::Split { left, right } => [left.filter(|c| c.kind != Kind::Context), *right],
            _ => [None, None],
        }
        .into_iter()
        .flatten()
    }

    fn height(&self, line_h: f32) -> f32 {
        match self {
            Row::FileHeader { .. } => HEADER_H,
            Row::Pad => PAD_H,
            Row::Gap { .. } | Row::PickHunk(_) => GAP_H,
            Row::Line { .. } | Row::Split { .. } => line_h,
            Row::Note { .. } => NOTE_H,
            Row::Image { .. } => IMAGE_H,
            Row::Region { side: None, .. } => REGION_H,
            Row::Region { .. } => SIDE_H,
        }
    }
}

/// A long fixed-pitch ASCII row can be wrapped by arithmetic. Even a
/// one-column viewport needs constant storage. Normal source lines keep
/// GPUI's measured word and grapheme boundaries.
pub enum Wraps {
    Measured(Vec<usize>),
    Fixed { columns: usize, count: usize },
}

impl Wraps {
    pub fn fixed(bytes: usize, columns: usize) -> Self {
        let columns = columns.max(1);
        Self::Fixed {
            columns,
            count: bytes.saturating_sub(1) / columns,
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Measured(cuts) => cuts.len(),
            Self::Fixed { count, .. } => *count,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, part: usize) -> Option<usize> {
        match self {
            Self::Measured(cuts) => cuts.get(part).copied(),
            Self::Fixed { columns, count } => (part < *count).then(|| columns * (part + 1)),
        }
    }

    pub fn part_at(&self, byte: usize) -> usize {
        match self {
            Self::Measured(cuts) => cuts.partition_point(|&i| i <= byte),
            Self::Fixed { columns, count } => (byte / columns).min(*count),
        }
    }
}

pub struct Layout {
    pub line_h: f32,
    pub rows: Vec<Row>,
    /// Prefix sum of row heights; `tops[i]` is row i's top and the last
    /// entry is the content height.
    pub tops: Vec<f32>,
    /// Row index of each file's header.
    pub file_rows: Vec<usize>,
    /// Hunk starts in display order, excluding folded files and revealed context.
    hunk_rows: Vec<usize>,
    /// The file each row belongs to.
    row_files: Vec<u32>,
    /// Display byte offsets of continuation rows. Unwrapped lines have no entry.
    wraps: HashMap<LineId, Wraps>,
}

impl Layout {
    fn new() -> Self {
        Self {
            line_h: LINE_H,
            rows: Vec::new(),
            tops: vec![0.],
            file_rows: Vec::new(),
            hunk_rows: Vec::new(),
            row_files: Vec::new(),
            wraps: HashMap::new(),
        }
    }

    fn push(&mut self, row: Row) {
        let top = self.height();
        self.tops.push(top + row.height(self.line_h));
        self.rows.push(row);
        self.row_files
            .push(self.file_rows.len().saturating_sub(1) as u32);
    }

    pub fn height(&self) -> f32 {
        *self.tops.last().unwrap()
    }

    /// The row covering content offset `y`, clamped to the ends.
    pub fn row_at(&self, y: f32) -> usize {
        let after = self.tops.partition_point(|&top| top <= y);
        after
            .saturating_sub(1)
            .min(self.rows.len().saturating_sub(1))
    }

    pub fn file_of(&self, row: usize) -> usize {
        self.row_files.get(row).map_or(0, |&file| file as usize)
    }

    pub fn file_top(&self, file: usize) -> f32 {
        self.tops[self.file_rows[file]]
    }

    /// Where the file ends: the next header's top, or the content height.
    pub fn file_bottom(&self, file: usize) -> f32 {
        match self.file_rows.get(file + 1) {
            Some(&row) => self.tops[row],
            None => self.height(),
        }
    }

    /// This layout with the bodies of collapsed files left out: their
    /// headers stay, so the file list still reads top to bottom.
    pub fn displayed(
        &self,
        collapsed: &[bool],
        picking: Option<&[FileModel]>,
        reviewing: bool,
        size: u8,
    ) -> Layout {
        let mut out = Layout::new();
        out.line_h = line_height(size as f32);
        for (file, &start) in self.file_rows.iter().enumerate() {
            let end = self
                .file_rows
                .get(file + 1)
                .copied()
                .unwrap_or(self.rows.len());
            out.file_rows.push(out.rows.len());
            let end = if collapsed.get(file).copied().unwrap_or(false) {
                start + 1
            } else {
                end
            };
            let first = self.hunk_rows.partition_point(|&row| row < start);
            let mut index = 0;
            for row in start..end {
                if self.hunk_rows.get(first + index) == Some(&row) {
                    out.hunk_rows.push(out.rows.len());
                    if picking.is_some_and(|files| {
                        if reviewing {
                            files[file].hunks.len() > index && !files[file].incomplete
                        } else {
                            files[file].pickable && files[file].hunks.len() > 1
                        }
                    }) {
                        out.push(Row::PickHunk(index));
                    }
                    index += 1;
                }
                out.push(self.rows[row].clone());
            }
        }
        out
    }

    /// Keep the seam and sticky header above the hunk's first line.
    pub fn jump(&self, y: f32, hunk: bool, forward: bool) -> Option<f32> {
        let rows = if hunk {
            &self.hunk_rows
        } else {
            &self.file_rows
        };
        let top = |&row: &usize| {
            if hunk {
                (self.tops[row] - HEADER_H - GAP_H - PAD_H).max(self.file_top(self.file_of(row)))
            } else {
                self.tops[row]
            }
        };
        let index = if forward {
            rows.partition_point(|row| top(row) <= y + 1.)
        } else {
            rows.partition_point(|row| top(row) < y - 1.)
                .checked_sub(1)?
        };
        rows.get(index).map(top)
    }

    pub fn breaks(&self, id: LineId) -> &Wraps {
        static EMPTY: Wraps = Wraps::Measured(Vec::new());
        self.wraps.get(&id).unwrap_or(&EMPTY)
    }

    pub fn fragment(&self, id: LineId, part: usize, len: usize) -> Range<usize> {
        let cuts = self.breaks(id);
        let from = if part == 0 {
            0
        } else {
            cuts.get(part - 1).unwrap_or(len)
        };
        from..cuts.get(part).unwrap_or(len)
    }

    /// Keep paired rows aligned by giving each the taller side's height.
    pub fn wrap(&mut self, mut measure: impl FnMut(LineId, bool) -> Wraps) {
        for (i, row) in self.rows.iter().enumerate() {
            let mut parts = 0;
            for cell in row.cells() {
                let breaks = measure(cell.line, matches!(row, Row::Split { .. }));
                if !breaks.is_empty() {
                    parts = parts.max(breaks.len());
                    self.wraps.insert(cell.line, breaks);
                }
            }
            self.tops[i + 1] = self.tops[i] + row.height(self.line_h) + parts as f32 * self.line_h;
        }
    }

    /// The first row showing `line`, on either side.
    pub fn row_of_line(&self, file: usize, line: LineId) -> Option<usize> {
        self.find_cell(file, |cell| cell.line == line)
    }

    pub fn find_cell(&self, file: usize, matches: impl Fn(Cell) -> bool) -> Option<usize> {
        let start = *self.file_rows.get(file)?;
        let end = self
            .file_rows
            .get(file + 1)
            .copied()
            .unwrap_or(self.rows.len());
        (start..end).find(|&row| self.rows[row].cells().any(&matches))
    }

    pub fn offset_in_row(&self, row: usize, offset: f32) -> f32 {
        (self.tops[row] + offset).min(self.tops[row + 1] - 1.)
    }
}

pub struct FileModel {
    /// The reader can fill these counts independently of the display budget.
    reader: Option<(Arc<dyn jiji_core::reader::Reader>, usize)>,
    incomplete: bool,
    /// Repo-relative path, `/`-separated.
    pub path: SharedString,
    /// The file's lines in `DiffDoc::lines`.
    pub lines: Range<LineId>,
    /// Original hunks only. Expanded context never belongs to a hunk.
    pub hunks: Vec<Range<LineId>>,
    pub pickable: bool,
    /// How many conflict regions the file holds (conflicted files only).
    pub regions: u32,
    pub revision: Option<SharedString>,
    pub dir: SharedString,
    pub name: SharedString,
    pub status: FileStatus,
    /// Only text with a file on each side has two columns in a split diff.
    pub paired: bool,
    pub renamed_from: Option<SharedString>,
    pub has_conflict: bool,
    pub added: u32,
    pub removed: u32,
    /// The file's widest line, in columns: sizes its horizontal pan range.
    pub max_cols: u32,
    /// An image file's sides, old then new; a missing side means the file
    /// was added or removed.
    pub images: Option<[Option<ImageSide>; 2]>,
}

impl FileModel {
    /// Only report a total when it describes the whole file.
    pub fn counts(&self) -> Option<(u32, u32)> {
        use jiji_core::jj::DiffStat;
        if !self.incomplete {
            return Some((self.added, self.removed));
        }
        let (reader, index) = self.reader.as_ref()?;
        match reader.known_stat(*index)? {
            DiffStat::Text { added, removed } => Some((added, removed)),
            DiffStat::Binary => Some((0, 0)),
            DiffStat::Unavailable => None,
        }
    }
}

/// One side of an image comparison.
pub struct ImageSide {
    /// The picture to decode, or why the side has none to show.
    pub picture: Result<Picture, Undrawable>,
    pub mime: SharedString,
    /// The side's full byte size, already phrased.
    pub size: String,
}

fn image_side(content: &jiji_core::snapshot::ImageContent) -> ImageSide {
    use base64::Engine as _;
    let picture = match (format_for(&content.mime), &content.data) {
        // The backend keeps a side's bytes back past its per-image cap, or
        // once the change's images have used what one diff carries.
        (_, None) if content.size > jiji_core::jj::MAX_IMAGE_INLINE_BYTES as u64 => {
            Err(Undrawable::TooLarge)
        }
        (_, None) => Err(Undrawable::OverBudget),
        (None, Some(_)) => Err(Undrawable::Unsupported),
        (Some(format), Some(data)) => base64::engine::general_purpose::STANDARD
            .decode(data)
            .map(|bytes| Picture::new(format, bytes))
            .map_err(|_| Undrawable::Corrupt),
    };
    ImageSide {
        picture,
        mime: content.mime.clone().into(),
        size: format_bytes(content.size),
    }
}

pub struct DiffDoc {
    tree: OnceLock<TreeIndex>,
    pub files: Vec<FileModel>,
    pub lines: Vec<Line>,
    pub unified: Layout,
    pub split: Layout,
    /// Digits in the widest line number across the diff (at least 2).
    pub digits: u32,
    pub added: u32,
    pub removed: u32,
    /// Whole-hunk groups per known language, run once per prepared document.
    jobs: Vec<HighlightJob>,
    /// Each line's syntax marks, sorted and non-overlapping, once its
    /// file's job has run. Set from the highlighter's threads while the
    /// document is on screen.
    marks: Box<[OnceLock<Vec<Mark>>]>,
}

struct Numbered {
    id: LineId,
    kind: Kind,
    old_no: Option<u32>,
    new_no: Option<u32>,
    pair: Option<u32>,
}

/// Include only complete files. Keep the subtotal separate from the
/// signal that it is safe to cache the tree and report exact counts.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct LineTotals {
    pub known: (u64, u64),
    pub complete: bool,
}

#[derive(Clone)]
pub struct TreeIndex {
    pub rows: Arc<Vec<TreeRow>>,
    pub totals: LineTotals,
}

impl DiffDoc {
    /// The paths and counts are immutable once every file is accounted
    /// for. Cache that tree on exactly this document. While counting,
    /// or when the review filter changes, keep the original file indices.
    pub fn tree_index(&self, include: Option<&dyn Fn(usize) -> bool>) -> TreeIndex {
        if include.is_none() {
            if let Some(ready) = self.tree.get() {
                return ready.clone();
            }
        }
        let mut totals = LineTotals {
            known: (0, 0),
            complete: true,
        };
        let files = self.files.iter().enumerate().filter_map(|(index, file)| {
            let counts = file.counts();
            if let Some((added, removed)) = counts {
                totals.known.0 += u64::from(added);
                totals.known.1 += u64::from(removed);
            } else {
                totals.complete = false;
            }
            if include.is_some_and(|show| !show(index)) {
                return None;
            }
            let (added, removed) = counts.unwrap_or_default();
            Some((
                index,
                TreeFile {
                    path: &file.path,
                    renamed_from: file.renamed_from.as_deref(),
                    status: file.status,
                    has_conflict: file.has_conflict,
                    added,
                    removed,
                },
            ))
        });
        let rows = Arc::new(indexed_tree(files));
        let index = TreeIndex { rows, totals };
        if index.totals.complete && include.is_none() {
            let _ = self.tree.set(index.clone());
        }
        index
    }

    /// A document with nothing in it: the surface before its first diff.
    pub fn empty() -> Self {
        Self {
            files: Vec::new(),
            lines: Vec::new(),
            unified: Layout::new(),
            split: Layout::new(),
            digits: 2,
            added: 0,
            removed: 0,
            jobs: Vec::new(),
            marks: Box::default(),
            tree: OnceLock::new(),
        }
    }

    /// A line's syntax marks: none until its file has been highlighted.
    pub fn marks(&self, line: LineId) -> &[Mark] {
        self.marks
            .get(line as usize)
            .and_then(OnceLock::get)
            .map_or(&[], Vec::as_slice)
    }

    #[cfg(test)]
    pub fn build(diff: &ChangeDiff) -> Self {
        Self::expanded(diff, &Expansion::new(), false)
    }

    pub(crate) fn expanded(diff: &ChangeDiff, expansion: &Expansion, paged: bool) -> Self {
        let mut doc = Self {
            files: Vec::with_capacity(diff.files.len()),
            lines: Vec::new(),
            unified: Layout::new(),
            split: Layout::new(),
            digits: 2,
            added: 0,
            removed: 0,
            jobs: Vec::new(),
            marks: Box::default(),
            tree: OnceLock::new(),
        };
        let mut max_no = 1u32;
        for (index, file) in diff.files.iter().enumerate() {
            let first_line = doc.lines.len();
            let mut ranges = Vec::new();
            doc.files.push(file_model(file));
            doc.push_both(|| Row::FileHeader { file: index as u32 }, true);
            let mut job = lang_for_path(&file.path).map(|lang| HighlightJob {
                lang,
                hunks: Vec::new(),
            });
            let before = (doc.added, doc.removed);
            match &file.content {
                FileDiffContent::Text {
                    hunks,
                    truncated,
                    gaps,
                } => {
                    if hunks.is_empty() {
                        doc.note("No content changes", false);
                    } else {
                        doc.push_both(|| Row::Pad, false);
                        let mut next = (1, 1);
                        for (i, hunk) in hunks.iter().enumerate() {
                            if let Some(skipped) =
                                hunk.new_start.checked_sub(next.1).filter(|&n| n > 0)
                            {
                                let text = gaps.get(i).map_or("", String::as_str);
                                let gap = Gap::new(i, skipped, text, expansion.get(&(index, i)));
                                let context = hunk.context.clone().map(SharedString::from);
                                doc.push_gap(gap, context, Some(next), false, &mut job);
                            }
                            let start = doc.lines.len() as LineId;
                            if !hunk.lines.is_empty() {
                                for layout in [&mut doc.unified, &mut doc.split] {
                                    layout.hunk_rows.push(layout.rows.len());
                                }
                            }
                            next = doc.push_lines(
                                &hunk.lines,
                                Some((hunk.old_start, hunk.new_start)),
                                &mut job,
                            );
                            ranges.push(start..doc.lines.len() as LineId);
                        }
                        let i = hunks.len();
                        if let Some(tail) = gaps.get(i).filter(|text| !text.is_empty()) {
                            let n = tail.lines().count() as u32;
                            let gap = Gap::new(i, n, tail, expansion.get(&(index, i)));
                            let shown = gap.shown;
                            doc.push_gap(gap, None, Some(next), true, &mut job);
                            next.0 += shown;
                            next.1 += shown;
                        }
                        max_no = max_no.max(next.0.max(next.1).saturating_sub(1));
                        doc.push_both(|| Row::Pad, false);
                    }
                    if *truncated {
                        doc.note(
                            "Diff truncated — this file changes more lines than Jiji renders",
                            false,
                        );
                    }
                }
                FileDiffContent::Conflict {
                    sections,
                    truncated,
                    ..
                } => {
                    doc.push_conflict(index, sections, expansion, &mut job);
                    if *truncated {
                        doc.note(
                            "Conflict truncated — this file holds more conflict content than Jiji renders",
                            false,
                        );
                    }
                }
                FileDiffContent::Image { .. } => {
                    doc.push_both(|| Row::Image { file: index as u32 }, false)
                }
                FileDiffContent::Binary { old_size, new_size } => {
                    doc.note(&binary_note(*old_size, *new_size), false)
                }
                FileDiffContent::TooLarge { old_size, new_size } => {
                    doc.note(&size_limit_note(file, *old_size, *new_size), false)
                }
                FileDiffContent::Omitted => doc.note(
                    if paged {
                        "Select this file or scroll here to load its diff"
                    } else {
                        "File omitted from this preview"
                    },
                    false,
                ),
            }
            let (added, removed) = (doc.added - before.0, doc.removed - before.1);
            let max_cols = doc.lines[first_line..].iter().map(|line| line.cols).max();
            let model = &mut doc.files[index];
            model.added = added;
            model.removed = removed;
            model.max_cols = max_cols.unwrap_or(0);
            if let FileDiffContent::Image { old, new } = &file.content {
                model.images = Some([old.as_ref().map(image_side), new.as_ref().map(image_side)]);
            }
            model.hunks = ranges;
            model.lines = first_line as LineId..doc.lines.len() as LineId;
            if let FileDiffContent::Conflict {
                sections, revision, ..
            } = &file.content
            {
                model.revision = revision.clone().map(SharedString::from);
                model.regions = sections
                    .iter()
                    .filter(|section| matches!(section, ConflictSection::Region { .. }))
                    .count() as u32;
            }
            if let Some(job) = job.filter(|job| !job.hunks.is_empty()) {
                job.enqueue(&mut doc.jobs);
            }
        }
        doc.digits = (max_no.max(1).ilog10() + 1).max(2);
        doc.marks = (0..doc.lines.len()).map(|_| OnceLock::new()).collect();
        doc
    }

    fn push_both(&mut self, mut row: impl FnMut() -> Row, header: bool) {
        for layout in [&mut self.unified, &mut self.split] {
            if header {
                layout.file_rows.push(layout.rows.len());
            }
            layout.push(row());
        }
    }

    fn note(&mut self, text: &str, danger: bool) {
        let text = SharedString::from(text.to_owned());
        self.push_both(
            || Row::Note {
                text: text.clone(),
                danger,
            },
            false,
        );
    }

    /// Store each line once. Numbering controls the counts and source
    /// targets independently of whether there are two sides to align.
    fn push_lines(
        &mut self,
        lines: &[DiffLine],
        start: Option<(u32, u32)>,
        job: &mut Option<HighlightJob>,
    ) -> (u32, u32) {
        let (mut old, mut new) = start.unwrap_or_default();
        let paired = self.files.last().is_some_and(|file| file.paired);
        let mut numbered = Vec::with_capacity(if paired { lines.len() } else { 0 });
        let mut job_lines = job.as_ref().map(|_| Vec::with_capacity(lines.len()));
        for line in lines {
            let kind = Kind::from(line.kind);
            let id = self.lines.len() as LineId;
            let stored = Line::new(line);
            if let Some(hunk) = &mut job_lines {
                hunk.push((id, kind, stored.text.clone()));
            }
            self.lines.push(stored);
            let old_no = (start.is_some() && kind != Kind::Added).then_some(old);
            let new_no = (start.is_some() && kind != Kind::Removed).then_some(new);
            let row = || Row::Line {
                line: id,
                kind,
                old_no,
                new_no,
            };
            self.unified.push(row());
            if start.is_some() {
                self.added += u32::from(kind == Kind::Added);
                self.removed += u32::from(kind == Kind::Removed);
                old += u32::from(old_no.is_some());
                new += u32::from(new_no.is_some());
            }
            if paired {
                numbered.push(Numbered {
                    id,
                    kind,
                    old_no,
                    new_no,
                    pair: line.pair,
                });
            } else {
                self.split.push(row());
            }
        }
        if let (Some(job), Some(hunk)) = (job, job_lines) {
            job.hunks.push(hunk);
        }
        split_rows(&numbered, &mut self.split);
        (old, new)
    }

    /// A conflicted file's merge structure: resolved runs as context, each
    /// region's sides as their diff from the base. Rendered full-width in
    /// both layouts; line coordinates are meaningless here and stay blank.
    fn push_conflict(
        &mut self,
        file: usize,
        sections: &[ConflictSection],
        expansion: &Expansion,
        job: &mut Option<HighlightJob>,
    ) {
        let total = sections
            .iter()
            .filter(|section| matches!(section, ConflictSection::Region { .. }))
            .count();
        let mut ordinal = 0;
        for (i, section) in sections.iter().enumerate() {
            match section {
                ConflictSection::Resolved { lines } => {
                    self.push_lines(lines, None, job);
                }
                ConflictSection::Elided { lines, text } => {
                    let gap = Gap::new(i, *lines, text, expansion.get(&(file, i)));
                    self.push_gap(gap, None, None, i + 1 == sections.len(), job);
                }
                ConflictSection::Region { sides } => {
                    ordinal += 1;
                    let heading = SharedString::from(format!("Conflict {ordinal} of {total}"));
                    self.push_both(
                        || Row::Region {
                            text: heading.clone(),
                            index: ordinal - 1,
                            sides: sides.len(),
                            side: None,
                        },
                        false,
                    );
                    for (index, side) in sides.iter().enumerate() {
                        // Two-sided regions order their sides exactly as
                        // the take verbs' "ours" and "theirs".
                        let name = match (sides.len(), index) {
                            (2, 0) => "Side #1 · ours".to_owned(),
                            (2, 1) => "Side #2 · theirs".to_owned(),
                            _ => format!("Side #{}", index + 1),
                        };
                        let caption = match &side.label {
                            Some(label) => format!("vs base · {label}"),
                            None => "vs base".to_owned(),
                        };
                        let (name, caption) =
                            (SharedString::from(name), SharedString::from(caption));
                        self.push_both(
                            || Row::Region {
                                text: name.clone(),
                                side: Some((index, caption.clone())),
                                index: ordinal - 1,
                                sides: sides.len(),
                            },
                            false,
                        );
                        self.push_lines(&side.lines, None, job);
                    }
                }
            }
        }
    }

    fn push_gap(
        &mut self,
        gap: Gap,
        context: Option<SharedString>,
        start: Option<(u32, u32)>,
        trailing: bool,
        job: &mut Option<HighlightJob>,
    ) {
        let hidden = gap.total - gap.shown;
        let band = || Row::Gap {
            skipped: hidden,
            expand: (!gap.text.is_empty()).then_some((gap.index, gap.shown)),
            context: context.clone(),
        };
        if !trailing || gap.shown == 0 {
            self.push_both(band, false);
        }
        if gap.shown == 0 {
            return;
        }
        // Grow toward the nearest hunk. Keep the band at the boundary
        // of the lines that are still hidden.
        let offset = if trailing { 0 } else { hidden };
        let lines: Vec<_> = gap
            .text
            .split_terminator('\n')
            .skip(offset as usize)
            .take(gap.shown as usize)
            .map(|text| DiffLine::plain(DiffLineKind::Context, text))
            .collect();
        let start = start.map(|(old, new)| (old + offset, new + offset));
        self.push_lines(&lines, start, job);
        if trailing {
            self.push_both(band, false);
        }
    }
}

struct Gap<'a> {
    index: usize,
    total: u32,
    text: &'a str,
    shown: u32,
}

impl<'a> Gap<'a> {
    fn new(index: usize, total: u32, text: &'a str, shown: Option<&u32>) -> Self {
        Self {
            index,
            total,
            text,
            shown: shown.copied().unwrap_or(0).min(total),
        }
    }
}

/// A diff as read and laid out, ready for the surface. The cache keeps it
/// and whatever shows it shares it, so a diff shown again is neither read
/// nor built again, and keeps the colours its first showing gave it.
#[derive(Clone)]
pub struct Prepared(Arc<PreparedInner>);

struct PreparedInner {
    bytes: usize,
    page: Option<Page>,
    diff: Arc<ChangeDiff>,
    doc: Arc<DiffDoc>,
    /// Highlight once, in a bounded number of batches. Even when a change
    /// contains hundreds of tiny files it needs only a few repaints.
    highlighting: OnceLock<Vec<Shared<Task<()>>>>,
}

impl Prepared {
    /// Lay `diff` out. It costs what the diff is long: call it off the UI
    /// thread.
    pub fn new(diff: Arc<ChangeDiff>) -> Self {
        Self::expanded(diff, &Expansion::new())
    }

    pub fn expanded(diff: Arc<ChangeDiff>, expansion: &Expansion) -> Self {
        Self::with_page(diff, expansion, None)
    }

    pub fn with_page(diff: Arc<ChangeDiff>, expansion: &Expansion, page: Option<Page>) -> Self {
        let mut doc = DiffDoc::expanded(&diff, expansion, page.is_some());
        if let Some(page) = &page {
            for (index, file) in doc.files.iter_mut().enumerate() {
                if file.incomplete {
                    file.reader = Some((page.reader.clone(), index));
                }
                if page.expanded == Some(index) {
                    file.pickable = false;
                }
            }
        }
        // Include both layouts, source payloads, display lines, the index
        // and headroom for syntax marks and shared allocations. This bounds
        // cache admission independently of OS and GPU asset caches.
        let bytes = 1024
            + diff.id.len()
            + diff.from.as_ref().map_or(0, String::len)
            + diff
                .files
                .iter()
                .map(|f| {
                    let copies = if matches!(f.content, FileDiffContent::Image { .. }) {
                        2
                    } else {
                        1
                    };
                    copies * f.content.estimated_bytes()
                        + 1344 // file model, file row and a possible directory
                        + 10 * (f.path.len() + f.renamed_from.as_ref().map_or(0, String::len))
                })
                .sum::<usize>()
            + [&doc.unified, &doc.split]
                .iter()
                .map(|layout| layout.rows.capacity() * (std::mem::size_of::<Row>() + 24))
                .sum::<usize>()
            + doc
                .lines
                .iter()
                .map(|line| {
                    288 + line.text.len() * 2
                        + line.source.as_ref().map_or(0, |s| s.len())
                        + line.changed.capacity() * 8
                        + line.columns.as_ref().map_or(0, |c| c.bytes())
                })
                .sum::<usize>();
        Self(Arc::new(PreparedInner {
            bytes,
            page,
            diff,
            doc: Arc::new(doc),
            highlighting: OnceLock::new(),
        }))
    }

    pub fn estimated_bytes(&self) -> usize {
        self.0.bytes
    }

    pub fn page(&self) -> Option<&Page> {
        self.0.page.as_ref()
    }

    pub fn diff(&self) -> &Arc<ChangeDiff> {
        &self.0.diff
    }

    pub fn doc(&self) -> &Arc<DiffDoc> {
        &self.0.doc
    }

    /// Start with the first hunks, then at most eight batches covering
    /// the remainder. A cache hit can share any outstanding jobs.
    pub fn highlighting(&self, executor: &BackgroundExecutor) -> &[Shared<Task<()>>] {
        self.0.highlighting.get_or_init(|| {
            let n = self.0.doc.jobs.len();
            let batch = n.div_ceil(8).max(1);
            (0..n.min(1))
                .chain((1..n).step_by(batch))
                .map(|job| {
                    let end = if job == 0 { 1 } else { (job + batch).min(n) };
                    let doc = self.0.doc.clone();
                    let priority = if job == 0 {
                        gpui::Priority::High
                    } else {
                        gpui::Priority::Medium
                    };
                    executor
                        .spawn_with_priority(priority, async move {
                            for group in &doc.jobs[job..end] {
                                for (line, marks) in group.run() {
                                    let _ = doc.marks[line as usize].set(marks);
                                }
                            }
                        })
                        .shared()
                })
                .collect()
        })
    }
}

fn file_model(file: &FileDiff) -> FileModel {
    let (dir, name) = match file.path.rfind('/') {
        Some(slash) => file.path.split_at(slash + 1),
        None => ("", file.path.as_str()),
    };
    FileModel {
        reader: None,
        incomplete: matches!(
            file.content,
            FileDiffContent::Omitted
                | FileDiffContent::TooLarge { .. }
                | FileDiffContent::Conflict { .. }
                | FileDiffContent::Text {
                    truncated: true,
                    ..
                }
        ),
        path: file.path.clone().into(),
        lines: 0..0,
        hunks: Vec::new(),
        pickable: crate::logic::split::can_select_hunks(file),
        regions: 0,
        revision: None,
        dir: dir.to_owned().into(),
        name: name.to_owned().into(),
        status: file.status,
        paired: matches!(file.content, FileDiffContent::Text { .. })
            && !matches!(file.status, FileStatus::Added | FileStatus::Removed),
        renamed_from: file.renamed_from.clone().map(SharedString::from),
        has_conflict: file.has_conflict,
        added: 0,
        removed: 0,
        max_cols: 0,
        images: None,
    }
}

/// Aligns each changed block on the backend's similarity pairs: a paired
/// removed/added line shares one row, so what changed reads straight
/// across, and the unpaired stretches between anchors pack side by side.
/// A block with no pairs degenerates to positional packing.
fn split_rows(lines: &[Numbered], out: &mut Layout) {
    // Pair targets and added indices are both relative to the hunk.
    let mut removed: Vec<(Cell, Option<u32>)> = Vec::new();
    let mut added: Vec<(Cell, usize)> = Vec::new();

    fn flush(
        removed: &mut Vec<(Cell, Option<u32>)>,
        added: &mut Vec<(Cell, usize)>,
        out: &mut Layout,
    ) {
        let (mut i, mut j) = (0, 0);
        let pack = |i: &mut usize, j: &mut usize, end_i: usize, end_j: usize, out: &mut Layout| {
            for k in 0..(end_i - *i).max(end_j - *j) {
                out.push(Row::Split {
                    left: (*i + k < end_i).then(|| removed[*i + k].0),
                    right: (*j + k < end_j).then(|| added[*j + k].0),
                });
            }
            *i = end_i;
            *j = end_j;
        };
        for (r, &(_, pair)) in removed.iter().enumerate() {
            let Some(pair) = pair else { continue };
            // Pairs are monotonic. Search only the unconsumed suffix so
            // a large replacement visits each added line just once.
            // A truncated hunk can have many pairs past its last line.
            let pair = pair as usize;
            if added.last().is_none_or(|&(_, last)| pair > last) {
                continue;
            }
            let Some(offset) = added[j..].iter().position(|&(_, index)| index >= pair) else {
                continue;
            };
            let a = j + offset;
            if added[a].1 != pair {
                continue;
            }
            pack(&mut i, &mut j, r, a, out);
            out.push(Row::Split {
                left: Some(removed[i].0),
                right: Some(added[j].0),
            });
            i += 1;
            j += 1;
        }
        pack(&mut i, &mut j, removed.len(), added.len(), out);
        removed.clear();
        added.clear();
    }

    for (index, line) in lines.iter().enumerate() {
        let cell = |no: Option<u32>| Cell {
            line: line.id,
            no: no.unwrap_or(0),
            kind: line.kind,
        };
        match line.kind {
            Kind::Removed => removed.push((cell(line.old_no), line.pair)),
            Kind::Added => added.push((cell(line.new_no), index)),
            Kind::Context => {
                flush(&mut removed, &mut added, out);
                out.push(Row::Split {
                    left: Some(cell(line.old_no)),
                    right: Some(cell(line.new_no)),
                });
            }
        }
    }
    flush(&mut removed, &mut added, out);
}

/// Human-readable byte size, decimal units: "847 B", "24.1 KB", "3.2 MB".
pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes < 1000 {
        return format!("{bytes} B");
    }
    let mut value = bytes as f64;
    for unit in ["KB", "MB", "GB", "TB"] {
        value /= 1000.;
        if value < 1000. || unit == "TB" {
            return if value >= 100. {
                format!("{value:.0} {unit}")
            } else {
                format!("{} {unit}", (value * 10.).round() / 10.)
            };
        }
    }
    unreachable!()
}

/// An object header gives us the byte count even when the preview
/// skips both bodies. The image format is a hint from each path.
fn size_limit_note(file: &FileDiff, old: Option<u64>, new: Option<u64>) -> String {
    let side = |path: &str, size| {
        let bytes = format_bytes(size);
        match jiji_core::jj::image_mime(path) {
            Some(mime) => format!("{mime} · {bytes}"),
            None => bytes,
        }
    };
    let old = old.map(|n| side(file.renamed_from.as_deref().unwrap_or(&file.path), n));
    let new = new.map(|n| side(&file.path, n));
    match (old, new) {
        (Some(a), Some(b)) if a != b => format!("Preview limit exceeded — {a} → {b}"),
        (_, Some(b)) => format!("Preview limit exceeded — {b}"),
        (Some(a), None) => format!("Preview limit exceeded — was {a}"),
        _ => "This file exceeds the automatic preview limit.".into(),
    }
}

/// The one line a binary file's diff gets: what the sizes say about the
/// change. A missing side means the file was added or removed.
fn binary_note(old: Option<u64>, new: Option<u64>) -> String {
    match (old, new) {
        (Some(old), Some(new)) if old == new => format!("Binary file — {}", format_bytes(new)),
        (Some(old), Some(new)) => {
            let sign = if new > old { "+" } else { "−" };
            format!(
                "Binary file — {} → {} ({sign}{})",
                format_bytes(old),
                format_bytes(new),
                format_bytes(old.abs_diff(new))
            )
        }
        (None, Some(new)) => format!("Binary file — {}", format_bytes(new)),
        (Some(old), None) => format!("Binary file — was {}", format_bytes(old)),
        (None, None) => "Binary file — no text diff".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiji_core::snapshot::{DiffHunk, DiffSegment};

    fn line(kind: DiffLineKind, text: &str, pair: Option<u32>) -> DiffLine {
        DiffLine {
            pair,
            ..DiffLine::plain(kind, text)
        }
    }

    fn text_file(path: &str, hunks: Vec<DiffHunk>) -> FileDiff {
        FileDiff {
            path: path.to_owned(),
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

    fn doc(hunks: Vec<DiffHunk>) -> DiffDoc {
        DiffDoc::build(&ChangeDiff {
            id: "x".into(),
            from: None,
            files: vec![text_file("src/a.txt", hunks)],
            truncated: false,
        })
    }

    #[test]
    fn numbers_lines_and_reports_the_gap_above_a_hunk() {
        use DiffLineKind::*;
        let doc = doc(vec![DiffHunk {
            old_start: 10,
            new_start: 12,
            context: Some("fn main()".into()),
            lines: vec![
                line(Context, "a", None),
                line(Removed, "b", None),
                line(Added, "c", None),
                line(Context, "d", None),
            ],
        }]);
        let rows = &doc.unified.rows;
        assert!(matches!(rows[0], Row::FileHeader { file: 0 }));
        assert!(matches!(rows[2], Row::Gap { skipped: 11, .. }));
        let numbers: Vec<_> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Line { old_no, new_no, .. } => Some((*old_no, *new_no)),
                _ => None,
            })
            .collect();
        assert_eq!(
            numbers,
            vec![
                (Some(10), Some(12)),
                (Some(11), None),
                (None, Some(13)),
                (Some(12), Some(14)),
            ]
        );
        for view in [&doc.unified, &doc.split] {
            let read: Vec<_> = view
                .rows
                .iter()
                .flat_map(Row::cells)
                .map(|c| c.no)
                .collect();
            assert_eq!(read, [12, 11, 13, 14]);
        }
        assert_eq!((doc.added, doc.removed), (1, 1));
        assert_eq!(
            doc.unified.height(),
            HEADER_H + 2. * PAD_H + GAP_H + 4. * LINE_H
        );
    }

    #[test]
    fn split_rows_align_on_similarity_pairs() {
        use DiffLineKind::*;
        // Two removed, three added; removed[1] (index 1) pairs with the
        // last added line (index 4). The unpaired stretch before the anchor
        // packs side by side, then the pair shares a row.
        let doc = doc(vec![DiffHunk {
            old_start: 1,
            new_start: 1,
            context: None,
            lines: vec![
                line(Removed, "r0", None),
                line(Removed, "r1", Some(4)),
                line(Added, "a0", None),
                line(Added, "a1", None),
                line(Added, "a2", Some(1)),
            ],
        }]);
        let cells: Vec<_> = doc
            .split
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Split { left, right } => Some((
                    left.map(|c| doc.lines[c.line as usize].text.to_string()),
                    right.map(|c| doc.lines[c.line as usize].text.to_string()),
                )),
                _ => None,
            })
            .collect();
        let s = |v: &str| Some(v.to_owned());
        assert_eq!(
            cells,
            vec![(s("r0"), s("a0")), (None, s("a1")), (s("r1"), s("a2"))]
        );
    }

    #[test]
    fn fixed_wraps_and_exact_cuts_agree_at_the_end_and_in_shorter_split_cells() {
        for columns in [1, 2, 3, 64, 65, 100] {
            for len in [0, 1, 2, 64, 65, 127, 128, 129] {
                let fixed = Wraps::fixed(len, columns);
                let measured = Wraps::Measured((columns..len).step_by(columns).collect());
                assert_eq!(fixed.len(), measured.len());
                for i in 0..len + 2 {
                    assert_eq!(fixed.get(i), measured.get(i));
                    assert_eq!(fixed.part_at(i), measured.part_at(i));
                }
            }
        }
        let giant = Wraps::fixed(1 << 26, 0);
        assert_eq!(giant.get((1 << 26) - 2), Some((1 << 26) - 1));
        assert_eq!(giant.get((1 << 26) - 1), None);
    }

    #[test]
    fn long_segments_keep_control_escaping_tab_stops_and_emphasis_across_blocks() {
        let head = "a".repeat(3071);
        let long = format!("{head}中\t\x7f\u{80}{}", " ~".repeat(1024));
        let line = Line::new(&mixed(DiffLineKind::Added, &long, "end", None));
        let shown = format!("{head}中      {}end", " ~".repeat(1024));
        assert_eq!(line.text.as_ref(), shown);
        assert_eq!(line.source_text(), format!("{long}end"));
        let end = shown.len() as u32;
        let emphasized = end - 3..end;
        assert_eq!(line.changed, [emphasized]);
        let pure = " ~".repeat(8192);
        let ascii = Line::new(&DiffLine::plain(DiffLineKind::Added, &pure));
        assert_eq!(ascii.text.as_ref(), pure);
        assert!(ascii.source.is_none());
        assert_eq!(ascii.cols as usize, pure.len());
    }

    #[test]
    fn tabs_expand_for_display_and_copy_returns_the_source() {
        let stored = Line::new(&DiffLine {
            kind: DiffLineKind::Context,
            segments: vec![DiffSegment {
                text: "\tif x {\t// y".to_owned(),
                changed: false,
            }],
            pair: None,
        });
        assert_eq!(stored.text.to_string(), "    if x {  // y");
        assert_eq!(stored.cols, 16);
        assert_eq!(stored.source_slice(0..stored.text.len()), "\tif x {\t// y");
        assert_eq!(stored.source_slice(4..8), "if x");
    }

    #[test]
    fn an_image_side_says_why_it_has_no_picture() {
        let why = |mime: &str, size: u64, data: Option<&str>| {
            image_side(&jiji_core::snapshot::ImageContent {
                mime: mime.into(),
                size,
                data: data.map(str::to_owned),
            })
            .picture
            .err()
        };
        let cap = jiji_core::jj::MAX_IMAGE_INLINE_BYTES as u64;
        assert_eq!(why("image/png", cap + 1, None), Some(Undrawable::TooLarge));
        // Within the cap and still without bytes: the change's budget ran out.
        assert_eq!(why("image/png", cap, None), Some(Undrawable::OverBudget));
        assert_eq!(
            why("image/jxl", 3, Some("AAAA")),
            Some(Undrawable::Unsupported)
        );
        assert_eq!(
            why("image/png", 3, Some("not base64!")),
            Some(Undrawable::Corrupt)
        );
        // Bytes to decode: whether they draw is for the decoder to say.
        assert_eq!(why("image/heic", 3, Some("AAAA")), None);
    }

    #[test]
    fn row_lookup_clamps_and_maps_rows_to_files() {
        let two = DiffDoc::build(&ChangeDiff {
            id: "x".into(),
            from: None,
            files: vec![text_file("a", vec![]), text_file("b", vec![])],
            truncated: false,
        });
        let layout = &two.unified;
        assert_eq!(layout.row_at(-5.), 0);
        assert_eq!(layout.row_at(HEADER_H + 1.), 1);
        assert_eq!(layout.row_at(1e9), layout.rows.len() - 1);
        assert_eq!(layout.file_of(1), 0);
        assert_eq!(layout.file_of(layout.file_rows[1]), 1);
    }

    // ── Ported from the Tauri app's diff.test.ts ──

    fn hunk(old_start: u32, new_start: u32, lines: Vec<DiffLine>) -> DiffHunk {
        DiffHunk {
            old_start,
            new_start,
            context: None,
            lines,
        }
    }

    fn mixed(kind: DiffLineKind, same: &str, changed: &str, pair: Option<u32>) -> DiffLine {
        DiffLine {
            kind,
            segments: vec![
                DiffSegment {
                    text: same.to_owned(),
                    changed: false,
                },
                DiffSegment {
                    text: changed.to_owned(),
                    changed: true,
                },
            ],
            pair,
        }
    }

    fn file_doc(files: Vec<FileDiff>) -> DiffDoc {
        DiffDoc::build(&ChangeDiff {
            id: "x".into(),
            from: None,
            files,
            truncated: false,
        })
    }

    #[test]
    fn tree_cache_preserves_the_complete_tree_when_a_filter_hides_files() {
        let mut doc = file_doc(vec![
            text_file("one/a.rs", vec![]),
            text_file("two/b.rs", vec![]),
        ]);
        doc.files[0].added = 7;
        doc.files[1].removed = 3;
        doc.files[1].incomplete = true;
        let pending = doc.tree_index(None);
        assert!(!pending.totals.complete);
        assert_eq!(pending.totals.known, (7, 0));
        doc.files[1].incomplete = false;
        let complete = doc.tree_index(None);
        assert!(complete.totals.complete);
        assert_eq!(complete.totals.known, (7, 3));
        assert!(!Arc::ptr_eq(&pending.rows, &complete.rows));
        let filtered = doc.tree_index(Some(&|i| i == 1));
        assert_eq!(filtered.totals, complete.totals);
        assert_eq!(filtered.rows.len(), 2);
        assert!(matches!(&filtered.rows[1], TreeRow::File(f) if f.index == 1));
        assert!(Arc::ptr_eq(&complete.rows, &doc.tree_index(None).rows));
    }

    /// The split layout's line rows as (left, right) texts.
    fn split_texts(doc: &DiffDoc) -> Vec<(Option<String>, Option<String>)> {
        let text = |cell: Option<Cell>| cell.map(|c| doc.lines[c.line as usize].text.to_string());
        doc.split
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Split { left, right } => Some((text(*left), text(*right))),
                _ => None,
            })
            .collect()
    }

    /// The split layout's line rows as (left, right) numbers.
    fn split_numbers(doc: &DiffDoc) -> Vec<(Option<u32>, Option<u32>)> {
        doc.split
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Split { left, right } => Some((left.map(|c| c.no), right.map(|c| c.no))),
                _ => None,
            })
            .collect()
    }

    fn some(text: &str) -> Option<String> {
        Some(text.to_owned())
    }

    #[test]
    fn only_a_line_mixing_kept_and_changed_text_gets_intraline_emphasis() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            1,
            1,
            vec![
                mixed(Removed, "let x = ", "1", Some(1)),
                line(Added, "let x = 2", None),
                line(Context, "}", None),
            ],
        )]);
        let emphasized: Vec<bool> = doc.lines.iter().map(|l| !l.changed.is_empty()).collect();
        assert_eq!(emphasized, [true, false, false]);
        let digit = 8..9;
        assert_eq!(doc.lines[0].changed, [digit]);
    }

    #[test]
    fn counts_add_up_per_file_and_skip_what_is_not_text() {
        use DiffLineKind::*;
        let text = text_file(
            "src/a.ts",
            vec![
                hunk(
                    1,
                    1,
                    vec![
                        line(Removed, "x", None),
                        line(Added, "x", None),
                        line(Added, "x", None),
                    ],
                ),
                hunk(
                    9,
                    10,
                    vec![line(Context, "x", None), line(Added, "x", None)],
                ),
            ],
        );
        let doc = file_doc(vec![text]);
        assert_eq!((doc.files[0].added, doc.files[0].removed), (3, 1));

        let binary = FileDiff {
            path: "logo.png".into(),
            status: FileStatus::Added,
            renamed_from: None,
            has_conflict: false,
            content: FileDiffContent::Binary {
                old_size: None,
                new_size: Some(2048),
            },
        };
        let one = text_file("src/a.ts", vec![hunk(1, 1, vec![line(Added, "x", None)])]);
        let doc = file_doc(vec![binary, one.clone(), one]);
        assert_eq!((doc.files[0].added, doc.files[0].removed), (0, 0));
        assert_eq!((doc.added, doc.removed), (2, 0));
    }

    #[test]
    fn context_fills_both_sides_with_its_own_numbers() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            10,
            12,
            vec![line(Context, "a", None), line(Context, "b", None)],
        )]);
        assert_eq!(
            split_numbers(&doc),
            [(Some(10), Some(12)), (Some(11), Some(13))]
        );
        assert!(doc.split.rows.iter().all(|row| match row {
            Row::Split { left, right } =>
                left.is_some_and(|c| c.kind == Kind::Context)
                    && right.is_some_and(|c| c.kind == Kind::Context),
            _ => true,
        }));
    }

    #[test]
    fn an_unpaired_removed_run_sits_beside_the_added_run_after_it() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            5,
            5,
            vec![
                line(Context, "c", None),
                line(Removed, "old1", None),
                line(Removed, "old2", None),
                line(Added, "new1", None),
                line(Context, "c", None),
            ],
        )]);
        assert_eq!(
            split_numbers(&doc),
            [
                (Some(5), Some(5)),
                (Some(6), Some(6)),
                (Some(7), None),
                (Some(8), Some(7))
            ]
        );
        assert_eq!(split_texts(&doc)[1], (some("old1"), some("new1")));
        assert_eq!(split_texts(&doc)[2], (some("old2"), None));
    }

    #[test]
    fn a_pure_insertion_leaves_the_old_side_empty() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            3,
            3,
            vec![
                line(Context, "c", None),
                line(Added, "a", None),
                line(Added, "b", None),
            ],
        )]);
        assert_eq!(
            split_numbers(&doc),
            [(Some(3), Some(3)), (None, Some(4)), (None, Some(5))]
        );
    }

    #[test]
    fn runs_never_pair_across_a_context_line() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            1,
            1,
            vec![
                line(Removed, "r", None),
                line(Context, "c", None),
                line(Added, "a", None),
            ],
        )]);
        let kinds: Vec<_> = doc
            .split
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Split { left, right } => Some((left.map(|c| c.kind), right.map(|c| c.kind))),
                _ => None,
            })
            .collect();
        assert_eq!(
            kinds,
            [
                (Some(Kind::Removed), None),
                (Some(Kind::Context), Some(Kind::Context)),
                (None, Some(Kind::Added)),
            ]
        );
    }

    #[test]
    fn a_paired_row_keeps_each_side_s_own_emphasis() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            1,
            1,
            vec![
                mixed(Removed, "let x = ", "1", Some(1)),
                line(Added, "let x = 2", Some(0)),
            ],
        )]);
        let rows: Vec<_> = doc
            .split
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Split { left, right } => Some((left.unwrap(), right.unwrap())),
                _ => None,
            })
            .collect();
        assert_eq!(rows.len(), 1);
        let (left, right) = rows[0];
        assert!(!doc.lines[left.line as usize].changed.is_empty());
        assert!(doc.lines[right.line as usize].changed.is_empty());
    }

    #[test]
    fn a_pair_shares_a_row_with_the_unpaired_lines_packed_above_and_below() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            1,
            1,
            vec![
                line(Removed, "// gone comment", None),
                line(Removed, "// more comment", None),
                line(Removed, "unsafe impl Old {}", Some(4)),
                line(Removed, "struct Zzz;", None),
                line(Added, "unsafe impl New {}", Some(2)),
            ],
        )]);
        assert_eq!(
            split_texts(&doc),
            [
                (some("// gone comment"), None),
                (some("// more comment"), None),
                (some("unsafe impl Old {}"), some("unsafe impl New {}")),
                (some("struct Zzz;"), None),
            ]
        );
    }

    #[test]
    fn unpaired_added_lines_pack_before_their_block_s_pair() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            1,
            1,
            vec![
                line(Removed, "old call", Some(3)),
                line(Added, "// why", None),
                line(Added, "// because", None),
                line(Added, "new call", Some(0)),
            ],
        )]);
        assert_eq!(
            split_texts(&doc),
            [
                (None, some("// why")),
                (None, some("// because")),
                (some("old call"), some("new call")),
            ]
        );
    }

    #[test]
    fn several_pairs_align_and_the_stretches_between_them_pack() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            1,
            1,
            vec![
                line(Removed, "a", Some(3)),
                line(Removed, "b", None),
                line(Removed, "c", Some(5)),
                line(Added, "a2", Some(0)),
                line(Added, "mid", None),
                line(Added, "c2", Some(2)),
                line(Added, "tail", None),
            ],
        )]);
        assert_eq!(
            split_texts(&doc),
            [
                (some("a"), some("a2")),
                (some("b"), some("mid")),
                (some("c"), some("c2")),
                (None, some("tail")),
            ]
        );
    }

    #[test]
    fn dangling_or_reused_pairs_leave_the_next_alignment_intact() {
        use DiffLineKind::*;
        let doc = doc(vec![hunk(
            1,
            1,
            vec![
                line(Removed, "r0", Some(5)),
                line(Removed, "r1", Some(4)), // already packed
                line(Removed, "r2", Some(7)),
                line(Removed, "r3", Some(8)), // truncated
                line(Added, "a0", None),
                line(Added, "a1", Some(0)),
                line(Added, "a2", None),
                line(Added, "a3", Some(2)),
            ],
        )]);
        assert_eq!(
            split_texts(&doc),
            [
                (None, some("a0")),
                (some("r0"), some("a1")),
                (some("r1"), some("a2")),
                (some("r2"), some("a3")),
                (some("r3"), None),
            ]
        );
    }

    /// Two hunks: the first covers new lines 5 to 6, the second starts at
    /// 20, so thirteen unchanged lines lie between them and four above.
    fn two_hunks() -> Vec<DiffHunk> {
        use DiffLineKind::*;
        vec![
            hunk(
                5,
                5,
                vec![
                    line(Context, "c", None),
                    line(Removed, "r", None),
                    line(Added, "a", None),
                ],
            ),
            hunk(20, 20, vec![line(Context, "c", None)]),
        ]
    }

    #[test]
    fn expanded_context_is_numbered_but_outside_the_patch() {
        let mut file = text_file("src/a.txt", two_hunks());
        let FileDiffContent::Text { gaps, .. } = &mut file.content else {
            unreachable!()
        };
        *gaps = vec!["1\n2\n3\n4\n".into(), "shared\n".repeat(13), "last".into()];
        let diff = ChangeDiff {
            id: "x".into(),
            from: None,
            files: vec![file],
            truncated: false,
        };
        let expansion = Expansion::from([((0, 0), 2), ((0, 1), 1), ((0, 2), 1)]);
        let doc = DiffDoc::expanded(&diff, &expansion, false);
        assert_eq!(
            shape(&doc.split),
            ["gap:2", "3/3", "4/4", "5/5", "6/6", "gap:12", "19/19", "20/20", "21/21", "gap:0"]
        );
        assert_eq!((doc.added, doc.removed), (1, 1));
        assert_eq!(doc.lines[0].text.as_ref(), "3");
        assert_eq!(doc.lines.last().unwrap().text.as_ref(), "last");
        let hunks = crate::logic::split::file_hunks(&diff.files[0]);
        for n in [3, 4, 19, 21] {
            assert!(crate::logic::menu::hunk_at(hunks, (Some(n), Some(n))).is_none());
        }
        for layout in [&doc.unified, &doc.split] {
            let first = layout.jump(0., true, true).unwrap();
            let second = layout.jump(first, true, true).unwrap();
            assert_eq!(layout.jump(second, true, false), Some(first));
            assert_eq!(layout.jump(second, true, true), None);
            assert_eq!(
                layout
                    .displayed(&[true], None, false, CODE_SIZE)
                    .jump(0., true, true),
                None
            );
        }
        assert_eq!(hunks, two_hunks());
    }

    /// A layout's rows past the file's header and padding, as the old
    /// tests named them.
    fn shape(layout: &Layout) -> Vec<String> {
        layout
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Gap { skipped, .. } => Some(format!("gap:{skipped}")),
                Row::Line { kind, .. } => Some(format!("{kind:?}").to_lowercase()),
                Row::Split { left, right } => Some(format!(
                    "{}/{}",
                    left.map_or("-".into(), |c| c.no.to_string()),
                    right.map_or("-".into(), |c| c.no.to_string()),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn both_layouts_interleave_gap_rows_with_their_lines() {
        let doc = doc(two_hunks());
        assert_eq!(
            shape(&doc.unified),
            ["gap:4", "context", "removed", "added", "gap:13", "context"]
        );
        assert_eq!(
            shape(&doc.split),
            ["gap:4", "5/5", "6/6", "gap:13", "20/20"]
        );
        // Nothing skipped from line one: no gap row at all.
        let from_the_top = self::doc(vec![hunk(1, 1, vec![line(DiffLineKind::Added, "a", None)])]);
        assert_eq!(shape(&from_the_top.unified), ["added"]);
    }

    #[test]
    fn the_gutter_fits_the_widest_line_number_on_either_side() {
        use DiffLineKind::*;
        assert_eq!(
            doc(vec![hunk(1, 1, vec![line(Added, "a", None)])]).digits,
            2
        );
        let tall = hunk(
            996,
            8,
            vec![
                line(Context, "c", None),
                line(Removed, "r", None),
                line(Context, "c", None),
                line(Context, "c", None),
            ],
        );
        assert_eq!(doc(vec![tall]).digits, 3);
    }

    #[test]
    fn a_file_is_as_wide_as_its_widest_line_with_tabs_at_four() {
        use DiffLineKind::*;
        let widest = doc(vec![
            hunk(
                1,
                1,
                vec![
                    line(Context, "short", None),
                    line(Added, &"a".repeat(40), None),
                ],
            ),
            hunk(9, 9, vec![line(Removed, "\tindented", None)]),
        ]);
        assert_eq!(widest.files[0].max_cols, 40);
        let tabs = doc(vec![hunk(1, 1, vec![line(Added, "\t\tab", None)])]);
        assert_eq!(tabs.files[0].max_cols, 10);
        // A line's segments add up.
        let segmented = doc(vec![hunk(1, 1, vec![mixed(Added, "one", "twotwo", None)])]);
        assert_eq!(segmented.files[0].max_cols, 9);
    }

    #[test]
    fn sizes_read_in_the_unit_that_suits_them() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(847), "847 B");
        assert_eq!(format_bytes(1000), "1 KB");
        assert_eq!(format_bytes(24_140), "24.1 KB");
        assert_eq!(format_bytes(153_600), "154 KB");
        assert_eq!(format_bytes(3_212_000), "3.2 MB");
        assert_eq!(format_bytes(7_400_000_000), "7.4 GB");
    }

    #[test]
    fn skipped_files_keep_each_sides_size_and_path_without_claiming_exact_totals() {
        let mut image = text_file("new.png", vec![]);
        image.renamed_from = Some("old.jpeg".into());
        let big = Some(24_000_000);
        image.content = FileDiffContent::TooLarge {
            old_size: Some(2000),
            new_size: big,
        };
        assert_eq!(
            size_limit_note(&image, Some(2000), big),
            "Preview limit exceeded — image/jpeg · 2 KB → image/png · 24 MB"
        );
        let mut doc = file_doc(vec![image, text_file("known.txt", vec![])]);
        doc.files[1].added = 9;
        let counts = doc.tree_index(None).totals;
        assert!(!counts.complete);
        assert_eq!(counts.known, (9, 0));
    }

    #[test]
    fn a_binary_file_tells_what_its_sizes_say() {
        assert_eq!(binary_note(None, Some(2048)), "Binary file — 2 KB");
        assert_eq!(binary_note(Some(2048), None), "Binary file — was 2 KB");
        assert_eq!(
            binary_note(Some(47_000), Some(47_900)),
            "Binary file — 47 KB → 47.9 KB (+900 B)"
        );
        assert_eq!(
            binary_note(Some(5000), Some(1200)),
            "Binary file — 5 KB → 1.2 KB (−3.8 KB)"
        );
        assert_eq!(binary_note(Some(512), Some(512)), "Binary file — 512 B");
        assert_eq!(binary_note(None, None), "Binary file — no text diff");
    }

    fn conflicted() -> FileDiff {
        use DiffLineKind::*;
        let side = |label: Option<&str>, theirs: &str| jiji_core::snapshot::ConflictSideDiff {
            label: label.map(str::to_owned),
            lines: vec![line(Removed, "base", None), line(Added, theirs, None)],
        };
        FileDiff {
            path: "src/a.ts".into(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: true,
            content: FileDiffContent::Conflict {
                revision: None,
                sections: vec![
                    ConflictSection::Elided {
                        lines: 4,
                        text: String::new(),
                    },
                    ConflictSection::Resolved {
                        lines: vec![line(Context, "shared", None)],
                    },
                    ConflictSection::Region {
                        sides: vec![
                            side(None, "ours"),
                            side(Some("feat: theirs"), "a much longer theirs line"),
                        ],
                    },
                    ConflictSection::Resolved {
                        lines: vec![line(Context, "tail", None)],
                    },
                ],
                truncated: false,
            },
        }
    }

    #[test]
    fn a_conflict_reads_in_order_resolved_runs_around_each_side() {
        let doc = file_doc(vec![conflicted()]);
        let read: Vec<String> = doc
            .unified
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Gap { skipped, .. } => Some(format!("gap:{skipped}")),
                Row::Line { line, .. } => Some(doc.lines[*line as usize].text.to_string()),
                Row::Region { text, side, .. } => Some(match side {
                    Some((_, side)) => format!("{text} ({side})"),
                    None => text.to_string(),
                }),
                _ => None,
            })
            .collect();
        assert_eq!(
            read,
            [
                "gap:4",
                "shared",
                "Conflict 1 of 1",
                "Side #1 · ours (vs base)",
                "base",
                "ours",
                "Side #2 · theirs (vs base · feat: theirs)",
                "base",
                "a much longer theirs line",
                "tail",
            ]
        );
        assert_eq!(doc.files[0].regions, 1);
        // The code column is as wide as the widest line of any side.
        assert_eq!(
            doc.files[0].max_cols,
            "a much longer theirs line".len() as u32
        );
    }

    #[gpui::test]
    fn highlighting_a_file_colours_only_its_own_lines(cx: &mut gpui::TestAppContext) {
        use DiffLineKind::*;
        let prepared = Prepared::new(Arc::new(ChangeDiff {
            id: "x".into(),
            from: None,
            files: vec![
                text_file(
                    "src/a.ts",
                    vec![hunk(1, 1, vec![line(Added, "let x = 1;", None)])],
                ),
                text_file(
                    "notes.unknown",
                    vec![hunk(1, 1, vec![line(Added, "let y = 2;", None)])],
                ),
            ],
            truncated: false,
        }));
        let _ = prepared.highlighting(&cx.executor());
        cx.run_until_parked();
        let doc = prepared.doc();
        let (known, foreign) = (doc.files[0].lines.start, doc.files[1].lines.start);
        assert!(!doc.marks(known).is_empty());
        assert!(doc.marks(foreign).is_empty());
    }
}
