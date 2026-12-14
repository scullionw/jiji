//! Literal, case-insensitive Find on the loaded page. Store the final byte
//! of each hit as a bit. A single character can occur millions of times in
//! one generated line. Seeking, painting and the overview need neither a
//! list of those ranges nor a second copy of all the characters.

use super::{DiffDoc, FindMatch, LineId, Range};

const WORD: usize = u64::BITS as usize;

struct Block {
    file: usize,
    line: Option<LineId>,
    base: u32,
    bits: u64,
    first: usize,
}

impl Block {
    fn ends(&self) -> impl Iterator<Item = u32> + '_ {
        let mut bits = self.bits;
        std::iter::from_fn(move || {
            if bits == 0 {
                return None;
            }
            let end = self.base + bits.trailing_zeros() + 1;
            bits &= bits - 1;
            Some(end)
        })
    }
}

#[derive(Default)]
pub(super) struct Matches {
    blocks: Vec<Block>,
    len: usize,
    chars: usize,
    ascii: bool,
}

impl Matches {
    pub(super) fn new(doc: &DiffDoc, query: &str) -> Self {
        let Some(pattern) = Literal::new(query) else {
            return Self::default();
        };
        let mut found = Self {
            ascii: pattern.ascii,
            chars: pattern.needle.len(),
            ..Self::default()
        };
        pattern.scan(doc, |file, line, base, bits| {
            found.blocks.push(Block {
                file,
                line,
                base,
                bits,
                first: found.len,
            });
            found.len += bits.count_ones() as usize;
        });
        found
    }

    pub(super) fn len(&self) -> usize {
        self.len
    }

    pub(super) fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// File-local positions survive a page replacement.
    pub(super) fn in_file(&self, file: usize) -> Range<usize> {
        let first = |file| {
            let i = self.blocks.partition_point(|b| b.file < file);
            self.blocks.get(i).map_or(self.len, |b| b.first)
        };
        first(file)..first(file + 1)
    }

    pub(super) fn header(&self, file: usize) -> Option<usize> {
        let i = self.blocks.partition_point(|b| b.file < file);
        let b = self.blocks.get(i)?;
        (b.file == file && b.line.is_none()).then_some(b.first)
    }

    pub(super) fn rows(&self) -> impl Iterator<Item = (usize, Option<LineId>)> + '_ {
        self.blocks
            .chunk_by(|a, b| a.file == b.file && a.line == b.line)
            .map(|row| (row[0].file, row[0].line))
    }

    fn range(&self, text: &str, end: u32) -> Range<u32> {
        // One-to-one folding preserves character count, but not byte width.
        let start = if self.ascii {
            end - self.chars as u32
        } else {
            text[..end as usize]
                .char_indices()
                .rev()
                .nth(self.chars - 1)
                .unwrap()
                .0 as u32
        };
        start..end
    }

    fn block(&self, index: usize) -> Option<&Block> {
        if index >= self.len {
            return None;
        }
        let i = self.blocks.partition_point(|b| b.first <= index) - 1;
        Some(&self.blocks[i])
    }

    /// While replacing a page, the old index still identifies the file,
    /// but its line numbers and byte offsets belong to the previous text.
    pub(super) fn file_at(&self, index: usize) -> Option<usize> {
        Some(self.block(index)?.file)
    }

    pub(super) fn get(&self, doc: &DiffDoc, index: usize) -> Option<FindMatch> {
        let b = self.block(index)?;
        let line = b.line.map(|id| {
            let end = b.ends().nth(index - b.first).unwrap();
            (id, self.range(&doc.lines[id as usize].text, end))
        });
        Some(FindMatch { file: b.file, line })
    }

    /// Painting a page full of the same byte needs one rectangle per
    /// visual row, plus a separate tint for the current occurrence.
    pub(super) fn highlights(
        &self,
        file: usize,
        id: LineId,
        text: &str,
        span: &Range<usize>,
        current: usize,
        mut paint: impl FnMut(bool, Range<u32>),
    ) {
        let mut run: Option<(bool, Range<u32>)> = None;
        self.visible(file, id, text, span, |n, range| {
            let active = n == current;
            if let Some((was_active, previous)) = &mut run {
                if *was_active == active && previous.end == range.start {
                    previous.end = range.end;
                    return;
                }
            }
            if let Some((active, range)) = run.replace((active, range)) {
                paint(active, range);
            }
        });
        if let Some((active, range)) = run {
            paint(active, range);
        }
    }

    /// Skip straight to the first block that can intersect the viewport.
    /// A hit can straddle a wrap point or a horizontal clipping boundary.
    fn visible(
        &self,
        file: usize,
        id: LineId,
        text: &str,
        span: &Range<usize>,
        mut paint: impl FnMut(usize, Range<u32>),
    ) {
        let first = (file, Some(id), (span.start & !(WORD - 1)) as u32);
        let i = self
            .blocks
            .partition_point(|b| (b.file, b.line, b.base) < first);
        for b in &self.blocks[i..] {
            if b.file != file || b.line != Some(id) {
                return;
            }
            for (n, end) in b.ends().enumerate() {
                if end as usize <= span.start {
                    continue;
                }
                let range = self.range(text, end);
                if range.start as usize >= span.end {
                    return;
                }
                paint(b.first + n, range);
            }
        }
    }
}

/// Compile once per query. The prefix table keeps a nearly matching
/// pasted string linear even on repetitive generated text.
pub(super) struct Literal {
    needle: Vec<char>,
    prefix: Vec<usize>,
    ascii: bool,
}

impl Literal {
    pub(super) fn new(query: &str) -> Option<Self> {
        if query.is_empty() {
            return None;
        }
        let needle: Vec<_> = query.chars().map(fold).collect();
        let mut prefix = vec![0; needle.len()];
        for i in 1..needle.len() {
            let mut n = prefix[i - 1];
            while n > 0 && needle[n] != needle[i] {
                n = prefix[n - 1];
            }
            prefix[i] = n + usize::from(needle[n] == needle[i]);
        }
        Some(Self {
            needle,
            prefix,
            ascii: query.is_ascii(),
        })
    }

    pub(super) fn count(&self, doc: &DiffDoc) -> usize {
        let mut total = 0;
        self.scan(doc, |_, _, _, bits| total += bits.count_ones() as usize);
        total
    }

    fn scan(&self, doc: &DiffDoc, mut emit: impl FnMut(usize, Option<LineId>, u32, u64)) {
        for (file, f) in doc.files.iter().enumerate() {
            let contains = |path: &str| {
                let mut any = false;
                self.words(path, |_, _| any = true);
                any
            };
            if f.renamed_from.as_ref().is_some_and(|p| contains(p)) || contains(&f.path) {
                emit(file, None, 0, 1);
            }
            for id in f.lines.clone() {
                self.words(&doc.lines[id as usize].text, |base, bits| {
                    emit(file, Some(id), base, bits);
                });
            }
        }
    }

    fn words(&self, text: &str, mut emit: impl FnMut(u32, u64)) {
        if text.len() < self.needle.len() || (!self.ascii && text.is_ascii()) {
            return;
        }
        if self.ascii && self.needle.len() == 1 {
            let byte = self.needle[0] as u8;
            for (i, chunk) in text.as_bytes().chunks(WORD).enumerate() {
                let mut bits = 0;
                for (j, c) in chunk.iter().enumerate() {
                    bits |= u64::from(c.eq_ignore_ascii_case(&byte)) << j;
                }
                if bits != 0 {
                    emit((i * WORD) as u32, bits);
                }
            }
            return;
        }
        let (mut base, mut bits, mut n) = (0, 0, 0);
        let mut consume = |last: usize, ch: char| {
            while n > 0 && self.needle[n] != ch {
                n = self.prefix[n - 1];
            }
            n += usize::from(self.needle[n] == ch);
            if n == self.needle.len() {
                n = 0; // Find moves past the hit. Overlapping hits do not count.
                let next = last & !(WORD - 1);
                if next != base {
                    if bits != 0 {
                        emit(base as u32, bits);
                    }
                    base = next;
                    bits = 0;
                }
                bits |= 1 << (last - base);
            }
        };
        if self.ascii {
            // Fold never maps a non-ASCII scalar to ASCII.
            for (at, byte) in text.bytes().enumerate() {
                consume(at, byte.to_ascii_uppercase() as char);
            }
        } else {
            for (at, ch) in text.char_indices() {
                consume(at + ch.len_utf8() - 1, fold(ch));
            }
        }
        if bits != 0 {
            emit(base as u32, bits);
        }
    }
}

/// One character as the find bar compares it. These are the rules of a
/// case-insensitive JavaScript regular expression without the `u` flag,
/// which the find bar always used: a character stands for its uppercase
/// when that is one character in the Basic Multilingual Plane, and not an
/// ASCII letter standing in for a non-ASCII one. So σ, Σ and final ς are
/// one letter, while ß is not "SS", the long ſ is not s, and the Kelvin
/// sign is not k.
fn fold(ch: char) -> char {
    let bmp = |ch: char| u32::from(ch) <= 0xFFFF;
    let mut upper = ch.to_uppercase();
    match (upper.next(), upper.next()) {
        (Some(up), None) if bmp(ch) && bmp(up) && (ch.is_ascii() || !up.is_ascii()) => up,
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::added_doc;
    use super::*;

    #[test]
    fn highlights_merge_only_touching_hits_with_the_same_tint() {
        let text = format!("{} aa", "a".repeat(70));
        let doc = added_doc("src", &[&text]);
        let found = Matches::new(&doc, "A");
        let id = doc.files[0].lines.start;
        let mut highlights = Vec::new();
        found.highlights(0, id, &text, &(60..73), 63, |current, range| {
            highlights.push((current, range));
        });
        assert_eq!(
            highlights,
            [
                (false, 60..63),
                (true, 63..64),
                (false, 64..70),
                (false, 71..73)
            ]
        );
        assert_eq!(found.len(), 72);
    }

    #[test]
    fn generated_text_keeps_every_hit_and_seeks_into_the_final_block() {
        let size = 1024 * 1024 + 37;
        let text = "a".repeat(size);
        let doc = added_doc("src", &[&text]);
        let found = Matches::new(&doc, "A");
        assert_eq!(found.len(), size);
        assert_eq!(found.blocks.len(), size.div_ceil(WORD));
        assert_eq!(found.rows().count(), 1);
        assert_eq!(found.in_file(0), 0..size);
        let id = doc.files[0].lines.start;
        let last = found.get(&doc, size - 1).unwrap();
        assert_eq!(last.line, Some((id, size as u32 - 1..size as u32)));
        assert!(found.get(&doc, size).is_none());
        let mut seen = Vec::new();
        found.visible(0, id, &text, &(size - 3..size), |n, range| {
            seen.push((n, range));
        });
        assert_eq!(seen.len(), 3);
        assert_eq!(seen[2], (size - 1, size as u32 - 1..size as u32));
        let almost = format!("{}b", "a".repeat(8192));
        assert!(Matches::new(&doc, &almost).is_empty());
    }

    // Compare the index and the count-only path to a deliberately
    // simple scan across byte boundaries, overlaps and variable-width folds.
    #[test]
    fn highlighting_and_unloaded_counts_agree_with_the_literal_rule() {
        assert_eq!(fold('ⱥ'), 'Ⱥ');
        let text = "abaBAaaaab ⱥxȺX ςΣσ一ß 🐈🙂 𐐀𐐨 Κόσμος!".repeat(9);
        let doc = added_doc("_", &[&text]);
        let id = doc.files[0].lines.start;
        let letters: Vec<_> = text.char_indices().map(|(i, ch)| (i, fold(ch))).collect();
        for query in [
            "a",
            "1",
            "AAAA",
            "AaAb",
            "aba",
            "AbaB",
            "ababa",
            "Ⱥx",
            "ⱥXȺ",
            "Σσ",
            "ς",
            "Σ一",
            "ß",
            "🙂",
            "𐐀",
            "ΚΌΣΜΟΣ",
            "!",
            "ςΣσ一ß 🐈🙂",
        ] {
            let pattern = Literal::new(query).unwrap();
            let length = pattern.needle.len();
            let found = Matches::new(&doc, query);
            let mut expected = Vec::new();
            let mut i = 0;
            while i + length <= letters.len() {
                if letters[i..i + length]
                    .iter()
                    .map(|(_, ch)| *ch)
                    .eq(pattern.needle.iter().copied())
                {
                    let end = letters.get(i + length).map_or(text.len(), |(at, _)| *at);
                    expected.push(letters[i].0 as u32..end as u32);
                    i += length;
                } else {
                    i += 1;
                }
            }
            assert_eq!(found.len(), expected.len(), "{query}");
            assert_eq!(pattern.count(&doc), expected.len(), "{query}");
            for (i, range) in expected.iter().enumerate() {
                assert_eq!(found.get(&doc, i).unwrap().line, Some((id, range.clone())));
            }
            for start in 0..text.len() {
                let span = start..(start + 9).min(text.len());
                let mut visible = Vec::new();
                found.visible(0, id, &text, &span, |n, range| visible.push((n, range)));
                let intersecting = expected
                    .iter()
                    .cloned()
                    .enumerate()
                    .filter(|(_, r)| r.end as usize > start && (r.start as usize) < span.end)
                    .collect::<Vec<_>>();
                assert_eq!(visible, intersecting, "{query} at {start}");
            }
        }
    }
}
