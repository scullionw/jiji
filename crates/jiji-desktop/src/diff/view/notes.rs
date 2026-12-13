//! Line notes use the ledger's source coordinates, independent of folding,
//! wrapping, alignment and how much of the change has been loaded.
use super::*;
use jiji_core::review::{Anchor, NoteState, Side as Source, Status};

/// Latest open note per side and line. Older notes at the same location
/// remain in the notes panel. Never draw a stale note on unrelated code.
#[derive(Default)]
pub(super) struct Markers(HashMap<(usize, Source, u32), usize>);

impl Markers {
    pub(super) fn new(review: Option<&Status>) -> Self {
        let Some(status) = review.filter(|s| !s.notes.is_empty()) else {
            return Self::default();
        };
        let files: HashMap<_, _> = status
            .files
            .iter()
            .enumerate()
            .map(|(i, f)| (f.path.as_str(), i))
            .collect();
        let mut markers = Self::default();
        for (index, note) in status.notes.iter().enumerate() {
            if note.resolved || note.state == NoteState::Stale {
                continue;
            }
            if let (Some(&file), Some((side, line))) = (
                files.get(note.path.as_str()),
                note.anchor.as_ref().and_then(|a| a.line),
            ) {
                markers.0.insert((file, side, line), index);
            }
        }
        markers
    }

    /// The two versions of a context line share a gutter in unified mode.
    pub(super) fn on_row(&self, file: usize, row: &Row) -> [Option<usize>; 2] {
        if self.0.is_empty() {
            return [None; 2];
        }
        let (old, new) = numbers(row);
        let at = |side, n| self.0.get(&(file, side, n)).copied();
        let left = old.and_then(|n| at(Source::Old, n));
        let right = new.and_then(|n| at(Source::New, n));
        if matches!(row, Row::Split { .. }) {
            [left, right]
        } else {
            [left.max(right), None]
        }
    }
}

fn numbers(row: &Row) -> (Option<u32>, Option<u32>) {
    match row {
        Row::Line { old_no, new_no, .. } => (*old_no, *new_no),
        Row::Split { left, right } => (left.map(|c| c.no), right.map(|c| c.no)),
        _ => (None, None),
    }
}

impl DiffSurface {
    /// Prefer the active end of a visible selection. Without one, use the
    /// first visible edit so a keyboard-only review can follow hunk jumps.
    pub fn review_line(&self) -> Option<(String, Anchor)> {
        let status = self.review.as_ref()?;
        let layout = self.layout();
        let geo = self.geo?;
        if self.stale || layout.rows.is_empty() {
            return None;
        }
        let first = layout.row_at(self.scroll_y + HEADER_H);
        let end = layout.row_at(self.scroll_y + geo.height());
        let at = |i: usize, side: Side| {
            let row = layout.rows.get(i)?;
            let (mut old, mut new) = numbers(row);
            if matches!(row, Row::Split { .. }) {
                match side {
                    Side::Left => new = None,
                    Side::Right => old = None,
                }
            }
            let file = layout.file_of(i);
            let f = status.files.get(file)?;
            if f.path != self.doc.files.get(file)?.path.as_ref() {
                return None;
            }
            Some((f.path.clone(), f.line_anchor(old, new)?))
        };
        if let Some(selection) = self
            .selection
            .filter(|s| (first..=end).contains(&s.head.row))
        {
            return at(selection.head.row, selection.side);
        }
        for i in first..=end {
            let row = layout.rows.get(i)?;
            for cell in row.cells().filter(|c| c.kind != Kind::Context) {
                let side = if cell.kind == Kind::Added {
                    Side::Right
                } else {
                    Side::Left
                };
                if let Some(target) = at(i, side) {
                    return Some(target);
                }
            }
        }
        None
    }

    pub fn scroll_to_anchor(&mut self, file: usize, anchor: Anchor, cx: &mut Context<Self>) {
        self.scroll_to_file(file, cx);
        let Some(f) = self.doc.files.get(file) else {
            return;
        };
        let Some(hunk) = anchor.hunk.checked_sub(1).and_then(|i| f.hunks.get(i)) else {
            self.requested_anchor = Some((file, anchor));
            return;
        };
        let layout = self.layout();
        let Some(first) = layout.row_of_line(file, hunk.start) else {
            return;
        };
        let row = anchor
            .line
            .and_then(|(side, number)| {
                layout.rows[first..]
                    .iter()
                    .take_while(|row| row.cells().any(|c| hunk.contains(&c.line)))
                    .position(|row| {
                        let (old, new) = numbers(row);
                        match side {
                            Source::Old => old == Some(number),
                            Source::New => new == Some(number),
                        }
                    })
                    .map(|offset| first + offset)
            })
            .unwrap_or(first);
        let y = (layout.tops[row] - HEADER_H - GAP_H).max(layout.file_top(file));
        self.go_to(y, y, cx);
    }
}
