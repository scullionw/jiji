//! The display and the split/discard verifier must agree on every line.
//! jj's unified formatter also word-diffs entire chunks. We only need
//! lines here, since the display refines its paired lines separately.

use super::*;
use jj_lib::diff_presentation::diff_by_line;
use std::ops::Range;

#[derive(Default)]
pub(super) struct LineHunk<'a> {
    pub left_line_range: Range<usize>,
    pub right_line_range: Range<usize>,
    pub lines: Vec<(DiffLineKind, &'a [u8])>,
}

impl<'a> LineHunk<'a> {
    fn extend(&mut self, kind: DiffLineKind, lines: impl Iterator<Item = &'a [u8]>) {
        let start = self.lines.len();
        self.lines.extend(lines.map(|line| (kind, line)));
        let n = self.lines.len() - start;
        if kind != DiffLineKind::Added {
            self.left_line_range.end += n;
        }
        if kind != DiffLineKind::Removed {
            self.right_line_range.end += n;
        }
    }
}

pub(super) fn line_hunks<'a>(
    old: &'a [u8],
    new: &'a [u8],
    mode: LineCompareMode,
) -> Vec<LineHunk<'a>> {
    use DiffLineKind::*;
    let mut hunks = Vec::new();
    let mut current = LineHunk::default();
    let diff = diff_by_line([old, new], &mode);
    let mut parts = diff.hunks().peekable();
    let newline = |b: &u8| *b == b'\n';
    while let Some(part) = parts.next() {
        if part.kind == DiffHunkKind::Different {
            current.extend(Removed, part.contents[0].split_inclusive(newline));
            current.extend(Added, part.contents[1].split_inclusive(newline));
            continue;
        }
        let mut lines = part.contents[1].split_inclusive(newline);
        if !current.lines.is_empty() {
            current.extend(Context, lines.by_ref().take(DIFF_CONTEXT_LINES));
        }
        let remaining = lines.clone().count();
        let keep = if parts.peek().is_some() {
            DIFF_CONTEXT_LINES
        } else {
            0
        };
        let skip = remaining.saturating_sub(keep);
        if skip > 0 {
            let left = current.left_line_range.end + skip;
            let right = current.right_line_range.end + skip;
            if !current.lines.is_empty() {
                hunks.push(current);
            }
            current = LineHunk {
                left_line_range: left..left,
                right_line_range: right..right,
                lines: Vec::new(),
            };
        }
        current.extend(Context, lines.skip(skip));
    }
    if !current.lines.is_empty() {
        hunks.push(current);
    }
    hunks
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::diff_presentation::unified::{unified_diff_hunks, DiffLineType};

    #[test]
    fn hunks_match_jj_at_context_boundaries_and_eof() {
        for n in 0..=10 {
            let gap = "same\r\n".repeat(n);
            let old = format!("{gap}delete\nfirst\n{gap}old\n{gap}");
            let new = format!("{gap}first\n{gap}fresh\nlast{gap}");
            for (a, b) in [
                ("", new.as_str()),
                (old.as_str(), ""),
                (&old, &new),
                (&new, &old),
                (&new, &new),
            ] {
                let mode = LineCompareMode::Exact;
                let want = unified_diff_hunks(
                    MergeDiff::new(a.into(), b.into()),
                    DIFF_CONTEXT_LINES,
                    mode,
                );
                let got = line_hunks(a.as_bytes(), b.as_bytes(), mode);
                assert_eq!(got.len(), want.len());
                for (h, expected) in got.iter().zip(want) {
                    assert_eq!(h.left_line_range, expected.left_line_range);
                    assert_eq!(h.right_line_range, expected.right_line_range);
                    assert_eq!(h.lines.len(), expected.lines.len());
                    for (&(kind, bytes), (ty, tokens)) in h.lines.iter().zip(expected.lines) {
                        let k = match ty {
                            DiffLineType::Context => DiffLineKind::Context,
                            DiffLineType::Added => DiffLineKind::Added,
                            DiffLineType::Removed => DiffLineKind::Removed,
                        };
                        assert_eq!(kind, k);
                        assert_eq!(
                            bytes,
                            tokens
                                .into_iter()
                                .flat_map(|(_, t)| t.iter().copied())
                                .collect::<Vec<_>>()
                        );
                    }
                }
            }
        }
    }
}
