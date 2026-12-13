//! Overview marks in the existing scrollbar strip. A run of changes in
//! one column paints as one bar, even for a file with thousands of lines.
//! Find uses the same space for its hits. Both use the displayed layout,
//! including wrapping, folds, context expansion and aligned split rows.

use std::collections::HashSet;
use std::ops::Range;

use gpui::{fill, Hsla, Window};

use super::{rect, FindMatch, Geo, Kind, Layout, Row, Theme};

/// Quantize before merging so both memory and drawing work stay bounded.
/// Positions are relative to the document and survive a window resize.
const STEPS: u16 = 512;

#[derive(Default)]
struct Marks(Vec<Range<u16>>);

impl Marks {
    fn add(&mut self, top: f32, bottom: f32) {
        let start = (top.floor() as u16).min(STEPS - 1);
        let end = (bottom.ceil() as u16).clamp(start + 1, STEPS);
        if let Some(run) = self.0.last_mut().filter(|run| run.end >= start) {
            run.end = run.end.max(end);
        } else {
            self.0.push(start..end);
        }
    }

    fn paint(&self, geo: &Geo, left: f32, width: f32, color: Hsla, window: &mut Window) {
        let y = |step| geo.top + (step as f32 * geo.height() / f32::from(STEPS)).round();
        for run in &self.0 {
            let top = y(run.start).min(geo.bottom - 1.);
            let bottom = y(run.end).max(top + 1.).min(geo.bottom);
            window.paint_quad(fill(rect(left, top, left + width, bottom), color));
        }
    }
}

#[derive(Default)]
pub(super) struct Ruler {
    added: Marks,
    removed: Marks,
    hits: Marks,
}

impl Ruler {
    pub(super) fn build(layout: &Layout, find: &[FindMatch], collapsed: &[bool]) -> Self {
        let mut ruler = Self::default();
        let scale = f32::from(STEPS) / layout.height().max(1.);
        // A matching line in a folded file gets a mark at its header.
        let mut headers = HashSet::new();
        let mut lines = HashSet::new();
        for found in find {
            match &found.line {
                Some((line, _)) if !collapsed[found.file] => {
                    lines.insert(*line);
                }
                _ => {
                    headers.insert(found.file);
                }
            }
        }
        for (index, row) in layout.rows.iter().enumerate() {
            let top = layout.tops[index] * scale;
            if find.is_empty() {
                let bottom = layout.tops[index + 1] * scale;
                for cell in row.cells() {
                    match cell.kind {
                        Kind::Added => ruler.added.add(top, bottom),
                        Kind::Removed => ruler.removed.add(top, bottom),
                        Kind::Context => {}
                    }
                }
            } else if matches!(row, Row::FileHeader { file } if headers.contains(&(*file as usize)))
                || row.cells().any(|cell| lines.contains(&cell.line))
            {
                ruler.hits.add(top, top);
            }
        }
        ruler
    }

    pub(super) fn paint(&self, geo: &Geo, t: &Theme, window: &mut Window) {
        // Keep both sides legible at the same height for a changed pair.
        let right = geo.right;
        self.removed
            .paint(geo, right - 5., 2., Theme::fade(t.del_fg, 0.70), window);
        self.added
            .paint(geo, right - 3., 2., Theme::fade(t.add_fg, 0.70), window);
        self.hits.paint(geo, right - 6., 5., t.warn, window);
    }
}

#[cfg(test)]
mod tests {
    use super::super::{find_in_doc, tests::needles, CODE_SIZE};
    use super::*;

    #[test]
    fn paired_rows_share_a_position_and_folded_hits_move_to_the_header() {
        let doc = needles();
        let open = [false, false];
        let changes = Ruler::build(&doc.split, &[], &open);
        assert_eq!(changes.removed.0.len(), 1);
        assert_eq!(changes.added.0.len(), 2);
        assert_eq!(changes.added.0[0], changes.removed.0[0]);
        assert!(changes.hits.0.is_empty());

        let found = find_in_doc(&doc, "needle");
        for layout in [&doc.split, &doc.unified] {
            let matches = Ruler::build(layout, &found, &open);
            assert!(matches.removed.0.is_empty() && matches.added.0.is_empty());
            // Two hits on one line and one in another file's name.
            assert_eq!(matches.hits.0.len(), 2);
            assert!(matches.hits.0[0].start > 0);
            let folded = [true, false];
            let layout = layout.displayed(&folded, None, false, CODE_SIZE);
            let matches = Ruler::build(&layout, &found, &folded);
            assert_eq!(matches.hits.0.len(), 2);
            assert_eq!(matches.hits.0[0].start, 0);
        }
    }

    #[test]
    fn adjacent_marks_merge_and_tiny_marks_never_vanish() {
        let mut marks = Marks::default();
        marks.add(0., 0.001);
        marks.add(1.2, 23.);
        marks.add(4., 9.);
        marks.add(27., 27.);
        marks.add(511.99, 512.01);
        assert_eq!(marks.0, [0..23, 27..28, 511..512]);
    }
}
