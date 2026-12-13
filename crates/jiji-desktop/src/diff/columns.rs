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

/// Constructed off the UI thread with the display text. No index for
/// ASCII or for short lines. Keep both ends to anchor the pan endpoints.
pub(super) fn measure(text: &str, scalars: usize) -> (u32, Box<[Stop]>) {
    if scalars == text.len() {
        return (scalars as u32, Box::default());
    }
    if text.len() <= STEP {
        return (text.width() as u32, Box::default());
    }
    let mut stops = Vec::new();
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
        let mut clusters = tail.graphemes(true);
        let start = col;
        for cluster in clusters.by_ref() {
            col += cluster.width().max(1) as u32;
            if col - start >= STEP as u32 {
                break;
            }
        }
        tail = clusters.as_str();
    }
    stops.push(Stop {
        byte: text.len() as u32,
        col,
    });
    (col, stops.into_boxed_slice())
}

impl Line {
    pub(super) fn ascii(&self) -> bool {
        self.stops.is_empty()
            && self.text.len() == self.cols as usize
            && (self.text.len() > STEP || self.text.is_ascii())
    }

    /// Find and initial pan use the same coordinates as the scrollbar.
    pub(super) fn column(&self, byte: u32) -> u32 {
        if self.ascii() {
            return byte;
        }
        let Some(i) = self
            .stops
            .partition_point(|p| p.byte <= byte)
            .checked_sub(1)
        else {
            return self.text[..byte as usize].width() as u32;
        };
        let from = self.stops[i];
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
    fn sparse_stops_respect_combining_marks_joiners_and_flag_pairs() {
        let text = format!("{}é🍁👩‍💻🇨🇦東京{}", "a".repeat(63), "🇨🇦🍎日本語".repeat(490));
        let mut expected = 0;
        let mut boundaries = HashSet::new();
        for (byte, cluster) in text.grapheme_indices(true) {
            boundaries.insert((byte as u32, expected));
            expected += cluster.width().max(1) as u32;
        }
        boundaries.insert((text.len() as u32, expected));
        let (cols, stops) = measure(&text, text.chars().count());
        assert_eq!(expected, cols);
        assert!(stops.len() < 100);
        for point in &stops {
            assert!(boundaries.contains(&(point.byte, point.col)));
        }
        assert!(!stops.iter().any(|p| p.byte == 64));
    }
}
