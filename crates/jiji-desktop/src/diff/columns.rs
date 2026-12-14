//! Sparse grapheme boundaries for horizontal scrolling. Logical columns
//! describe the scrollbar. GPUI supplies exact glyph positions within
//! the visible slice, including font fallback, ligatures and emoji.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::model::Line;

const STEP: usize = 64;

#[derive(Clone, Copy)]
pub(super) struct Stop {
    pub byte: u32,
    pub col: u32,
}

pub(super) struct Columns {
    pub stops: Box<[Stop]>,
    // Most text has one scalar per grapheme. Only allocate a bitset for
    // lines with clusters spanning multiple scalars. A resize can then
    // use char_indices without recomputing Unicode boundaries.
    joined: Box<[u64]>,
}

impl Columns {
    pub fn joined(&self, byte: usize) -> bool {
        self.joined
            .get(byte / 64)
            .is_some_and(|bits| bits & (1 << (byte % 64)) != 0)
    }

    pub fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + std::mem::size_of_val(&*self.stops)
            + std::mem::size_of_val(&*self.joined)
    }
}

/// Constructed off the UI thread with the display text. No index for
/// ASCII or for short lines. Keep both ends to anchor the pan endpoints.
pub(super) fn measure(text: &str, scalars: usize) -> (u32, Option<Box<Columns>>) {
    if scalars == text.len() {
        return (scalars as u32, None);
    }
    if text.len() <= STEP {
        return (text.width() as u32, None);
    }
    let mut stops = Vec::new();
    let mut joined = Vec::new();
    let mut col = 0;
    let mut tail = text;
    while !tail.is_empty() {
        stops.push(Stop {
            byte: (text.len() - tail.len()) as u32,
            col,
        });
        // Most of a generated line with a few non-ASCII strings can
        // still be skipped a block at a time. Look one byte ahead so a
        // combining mark cannot belong to the last skipped character.
        if tail.len() > STEP && tail.as_bytes()[..=STEP].is_ascii() {
            tail = &tail[STEP..];
            col += STEP as u32;
            continue;
        }
        let start = col;
        while !tail.is_empty() && col - start < STEP as u32 {
            let bytes = tail.as_bytes();
            if bytes.len() >= 2 && bytes[0].is_ascii() && bytes[1].is_ascii() {
                // Skip letters in an ASCII run, keeping the last one
                // for a possible combining mark in the next cluster.
                let end = (start + STEP as u32 - col) as usize;
                let mut n = 1;
                while n < end && n + 1 < bytes.len() && bytes[n + 1].is_ascii() {
                    n += 1;
                }
                tail = &tail[n..];
                col += n as u32;
                continue;
            }
            let base = text.len() - tail.len();
            let mut clusters = tail.grapheme_indices(true);
            for (i, cluster) in clusters.by_ref() {
                if cluster.len() == 1 {
                    col += 1;
                    // Stay with the Unicode iterator for isolated
                    // punctuation or spaces. Resume the cheap scan
                    // when we have a run of at least two safe bytes.
                    if bytes.get(i + 1..i + 4).is_some_and(|run| run.is_ascii()) {
                        break;
                    }
                } else {
                    for (at, _) in cluster.char_indices().skip(1) {
                        let byte = base + i + at;
                        if joined.is_empty() {
                            joined.resize(text.len().div_ceil(64), 0u64);
                        }
                        joined[byte / 64] |= 1 << (byte % 64);
                    }
                    col += cluster.width().max(1) as u32;
                }
                if col - start >= STEP as u32 {
                    break;
                }
            }
            tail = clusters.as_str();
        }
    }
    stops.push(Stop {
        byte: text.len() as u32,
        col,
    });
    (
        col,
        Some(Box::new(Columns {
            stops: stops.into_boxed_slice(),
            joined: joined.into_boxed_slice(),
        })),
    )
}

impl Line {
    pub(super) fn ascii(&self) -> bool {
        self.columns.is_none()
            && self.text.len() == self.cols as usize
            && (self.text.len() > STEP || self.text.is_ascii())
    }

    /// Find and initial pan use the same coordinates as the scrollbar.
    pub(super) fn column(&self, byte: u32) -> u32 {
        if self.ascii() {
            return byte;
        }
        let Some(columns) = &self.columns else {
            return self.text[..byte as usize].width() as u32;
        };
        let i = columns.stops.partition_point(|p| p.byte <= byte) - 1;
        let from = columns.stops[i];
        let tail = &self.text[from.byte as usize..byte as usize];
        from.col
            + tail
                .graphemes(true)
                .map(|g| g.width().max(1) as u32)
                .sum::<u32>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn mixed_ascii_runs_have_the_same_boundaries_as_whole_text_segmentation() {
        for sample in [
            "abcdefghi中👩‍💻",
            "hello é",
            "é🇨🇦🇯🇵東京  __characters_٩",
            "ab*\u{fe0f}\u{20e3}🇫🇷    éé\u{600}a",
            "e\u{308}très bien🫶🏾",
            "日本語が分かります。",
        ] {
            for prefix in [0, 1, STEP - 1, STEP, STEP + 1, 2 * STEP] {
                let text = "a".repeat(prefix) + &sample.repeat(96);
                let (cols, map) = measure(&text, text.chars().count());
                let map = map.unwrap();
                let mut width = 0;
                let mut stops = map.stops.iter().peekable();
                for (i, g) in text.grapheme_indices(true) {
                    if stops.peek().is_some_and(|p| p.byte == i as u32) {
                        assert_eq!(stops.next().unwrap().col, width);
                    }
                    for (j, _) in g.char_indices() {
                        assert_eq!(map.joined(i + j), j > 0);
                    }
                    width += g.width().max(1) as u32;
                }
                let last = stops.next().unwrap();
                assert_eq!((last.byte, last.col), (text.len() as u32, width));
                assert!(stops.next().is_none());
                assert_eq!(cols, width);
            }
        }
    }

    #[test]
    fn sparse_stops_respect_combining_marks_joiners_and_flag_pairs() {
        let text = format!("{}é🍁👩‍💻🇨🇦東京{}", "a".repeat(63), "🇨🇦🍎日本語".repeat(490));
        let mut expected = 0;
        let mut boundaries = HashSet::new();
        for (byte, cluster) in text.grapheme_indices(true) {
            boundaries.insert((byte as u32, expected));
            expected += cluster.width().max(1) as u32;
        }
        boundaries.insert((text.len() as u32, expected));
        let (cols, columns) = measure(&text, text.chars().count());
        let columns = columns.unwrap();
        let starts: HashSet<_> = boundaries.iter().map(|(byte, _)| *byte as usize).collect();
        for (i, _) in text.char_indices() {
            assert_ne!(columns.joined(i), starts.contains(&i));
        }
        let stops = columns.stops;
        assert_eq!(expected, cols);
        assert!(stops.len() < 100);
        for point in &stops {
            assert!(boundaries.contains(&(point.byte, point.col)));
        }
        assert!(!stops.iter().any(|p| p.byte == 64));
    }
}
