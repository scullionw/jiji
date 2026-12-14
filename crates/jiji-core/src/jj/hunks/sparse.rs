//! Pure renames and exact one-line edits need no per-line index.
//! The result is used for display, background counts and hunk verification.

use std::ops::Range;

use jj_lib::diff::{DiffHunkKind, DiffHunkRange};
use jj_lib::diff_presentation::LineCompareMode;
use memchr::{memchr, memmem, memrchr};

pub(in crate::jj) struct Edit {
    pub(in crate::jj) old: Range<usize>,
    pub(in crate::jj) new: Range<usize>,
    lengths: [usize; 2],
}

impl Edit {
    pub(in crate::jj) fn ranges(self) -> impl Iterator<Item = DiffHunkRange> {
        let matching = |a, b| DiffHunkRange {
            kind: DiffHunkKind::Matching,
            ranges: [a, b].into(),
        };
        let [left, right] = self.lengths;
        let prefix = (self.old.start > 0).then(|| matching(0..self.old.start, 0..self.new.start));
        let suffix =
            (self.old.end < left).then(|| matching(self.old.end..left, self.new.end..right));
        let changed = (!self.old.is_empty() || !self.new.is_empty()).then_some(DiffHunkRange {
            kind: DiffHunkKind::Different,
            ranges: [self.old, self.new].into(),
        });
        prefix.into_iter().chain(changed).chain(suffix)
    }
}

/// Compare whole blocks, then locate the first differing byte in the
/// boundary block. Neither common lines nor their hashes need storage.
fn common_prefix(a: &[u8], b: &[u8]) -> usize {
    const BLOCK: usize = 256;
    let full = a
        .as_chunks::<BLOCK>()
        .0
        .iter()
        .zip(b.as_chunks::<BLOCK>().0)
        .take_while(|(l, r)| l == r)
        .count()
        * BLOCK;
    full + a[full..]
        .iter()
        .zip(&b[full..])
        .take_while(|(l, r)| l == r)
        .count()
}

/// All shared lines must occur in the same order with the same multiplicity.
/// That makes every jj histogram anchor agree with these boundaries, even
/// when the unchanged prefix or suffix contains duplicate lines. Decline
/// ambiguous edits and whitespace folding. A substring check may decline
/// some safe cases, but can never miss a duplicate whole line.
pub(in crate::jj) fn at_most_one(old: &[u8], new: &[u8], mode: LineCompareMode) -> Option<Edit> {
    if mode != LineCompareMode::Exact || old.is_empty() || new.is_empty() {
        return None;
    }
    let common = common_prefix(old, new);
    if common == old.len() && common == new.len() {
        // Identical text with a new path or executable bit.
        return Some(Edit {
            old: common..common,
            new: common..common,
            lengths: [old.len(), new.len()],
        });
    }
    let start = memrchr(b'\n', &old[..common]).map_or(0, |i| i + 1);
    let line_end =
        |text: &[u8]| memchr(b'\n', &text[start..]).map_or(text.len(), |i| start + i + 1);
    let (mut a, mut b) = (line_end(old), line_end(new));
    if old[a..] != new[b..] {
        if old[a..] == new[start..] {
            b = start;
        } else if old[start..] == new[b..] {
            a = start;
        } else {
            return None;
        }
    }
    if (a > start && memmem::find(new, &old[start..a]).is_some())
        || (b > start && memmem::find(old, &new[start..b]).is_some())
    {
        return None;
    }
    Some(Edit {
        old: start..a,
        new: start..b,
        lengths: [old.len(), new.len()],
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::diff_presentation::diff_by_line;

    fn check(old: &[u8], new: &[u8]) -> bool {
        let Some(edit) = at_most_one(old, new, LineCompareMode::Exact) else {
            return false;
        };
        let expected = diff_by_line([old, new], &LineCompareMode::Exact);
        assert_eq!(
            edit.ranges().collect::<Vec<_>>(),
            expected.hunk_ranges().collect::<Vec<_>>(),
            "{old:?} -> {new:?}"
        );
        true
    }

    #[test]
    fn agrees_with_jj_on_short_inputs_including_empty_lines_and_missing_newlines() {
        // All pairs of up to six bytes over {'x', '\\n'}. The leading
        // bit is a length marker, so trailing zeroes are significant.
        let inputs: Vec<Vec<u8>> = (1u32..128)
            .map(|n| {
                (0..n.ilog2())
                    .map(|i| if (n >> i) & 1 == 0 { b'x' } else { b'\n' })
                    .collect()
            })
            .collect();
        let mut hits = 0;
        for a in &inputs {
            for b in &inputs {
                hits += usize::from(check(a, b));
            }
        }
        assert!(hits > 100);
    }

    #[test]
    fn matches_byte_ranges_at_block_edges_and_inside_repeated_context() {
        for size in [0, 1, 254, 255, 256, 257, 511, 512, 513, 4096] {
            let a = [vec![b'a'; size], b"x\r\nsame\n".to_vec()].concat();
            let b = [vec![b'a'; size], b"\xff\r\nsame\n".to_vec()].concat();
            assert!(check(&a, &b));
        }
        for n in [1, 2, 100, 101, 500] {
            let context = "same\n".repeat(n);
            let base = format!("{context}{context}");
            let insert = format!("{context}insert\n{context}");
            let replace = format!("{context}replacement\n{context}");
            assert!(check(base.as_bytes(), insert.as_bytes()));
            assert!(check(insert.as_bytes(), base.as_bytes()));
            assert!(check(insert.as_bytes(), replace.as_bytes()));
        }
        assert!(check(b"before\nold", b"before\nnew"));
        assert!(check(b"before\n", b"before\nnew"));
        assert!(check(b"old\n", b"new\n"));
        assert!(check(b"same\nsame\n", b"same\nsame\n"));
    }

    #[test]
    fn leaves_ambiguous_edits_and_nonliteral_comparisons_to_jj() {
        for mode in [
            LineCompareMode::IgnoreAllSpace,
            LineCompareMode::IgnoreSpaceChange,
        ] {
            assert!(at_most_one(b"a\nx\n", b"a\ny\n", mode).is_none());
        }
        for (old, new) in [
            ("a\na\n", "a\n"),
            ("a\nb\n", "b\nb\n"),
            ("a\nb\n", "c\nd\n"),
        ] {
            assert!(!check(old.as_bytes(), new.as_bytes()));
            assert!(!check(new.as_bytes(), old.as_bytes()));
        }
    }
}
