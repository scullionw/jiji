//! Moved blocks are navigation hints. They never change the patch, line
//! counts, selection coordinates, or the bytes used to anchor a review.
//! Pair unique triples of changed lines, then extend through matching
//! neighbors. A shared line dictionary gives exact comparisons without
//! keeping two forests of rendered hunks alive.
use std::collections::HashMap;

use crate::snapshot::{ChangeDiff, DiffLineKind, FileDiffContent};

const SEED: usize = 3;
const MAX_LINES: usize = 100_000;
const MAX_TEXT: usize = 12 << 20;
const MAX_BLOCKS: usize = 2048;

#[derive(
    Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, serde::Serialize, serde::Deserialize,
)]
pub struct Location {
    pub file: usize,
    pub added: bool,
    pub line: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Link {
    pub start: Location,
    pub other: Location,
    pub lines: u32,
}

#[derive(Default, Debug, serde::Serialize, serde::Deserialize)]
pub struct MovedBlocks {
    links: Vec<Link>,
}

impl MovedBlocks {
    pub fn in_diff(diff: &ChangeDiff) -> Self {
        let mut builder = Builder::default();
        for (file, f) in diff.files.iter().enumerate() {
            builder.content(file, &f.content);
        }
        builder.finish()
    }

    pub fn links(&self) -> &[Link] {
        &self.links
    }

    pub fn at(&self, location: Location) -> Option<Link> {
        let pos = self.links.partition_point(|l| l.start <= location);
        let link = self.links.get(pos.checked_sub(1)?)?;
        (link.start.file == location.file
            && link.start.added == location.added
            && location.line - link.start.line < link.lines)
            .then_some(*link)
    }
}

#[derive(Default)]
pub(crate) struct Builder {
    runs: Vec<Run>,
    text: HashMap<Box<str>, u32>,
    bytes: usize,
    lines: usize,
    overflow: bool,
}

struct Run {
    start: Location,
    ids: Vec<u32>,
}

impl Run {
    fn location(&self, at: usize) -> Location {
        Location {
            line: self.start.line + at as u32,
            ..self.start
        }
    }
}

#[derive(Clone, Copy, Default)]
enum Occurrence {
    #[default]
    None,
    One(usize, usize),
    Many,
}

impl Builder {
    pub(crate) fn content(&mut self, file: usize, content: &FileDiffContent) {
        let FileDiffContent::Text {
            hunks,
            truncated: false,
            ..
        } = content
        else {
            return;
        };
        for hunk in hunks {
            if self.overflow {
                return;
            }
            let mut old = hunk.old_start;
            let mut new = hunk.new_start;
            for lines in hunk.lines.chunk_by(|a, b| a.kind == b.kind) {
                let added = lines[0].kind == DiffLineKind::Added;
                if lines.len() >= SEED && lines[0].kind != DiffLineKind::Context {
                    let start = Location {
                        file,
                        added,
                        line: if added { new } else { old },
                    };
                    let strings: Vec<_> = lines
                        .iter()
                        .map(|line| {
                            line.segments
                                .iter()
                                .map(|s| s.text.as_str())
                                .collect::<String>()
                        })
                        .collect();
                    self.run(start, strings.iter().map(String::as_str));
                }
                if !added {
                    old += lines.len() as u32;
                }
                if lines[0].kind != DiffLineKind::Removed {
                    new += lines.len() as u32;
                }
            }
        }
    }

    pub(crate) fn raw(&mut self, start: Location, bytes: &[u8]) {
        if !self.overflow && bytes.iter().filter(|&&b| b == b'\n').take(2).count() >= 2 {
            if let Ok(text) = std::str::from_utf8(bytes) {
                self.run(start, text.lines());
            }
        }
    }

    fn run<'a>(&mut self, start: Location, lines: impl Iterator<Item = &'a str>) {
        if self.overflow {
            return;
        }
        let mut ids = Vec::new();
        for text in lines {
            let text = text.trim();
            self.lines += 1;
            self.bytes += text.len();
            if self.lines > MAX_LINES || self.bytes > MAX_TEXT {
                // A partial index cannot establish uniqueness.
                self.overflow = true;
                return;
            }
            let id = if let Some(id) = self.text.get(text) {
                *id
            } else {
                let id = self.text.len() as u32;
                self.text.insert(text.into(), id);
                id
            };
            ids.push(id);
        }
        if ids.len() >= SEED {
            self.runs.push(Run { start, ids });
        }
    }

    pub(crate) fn finish(self) -> MovedBlocks {
        if self.overflow
            || !self.runs.iter().any(|r| r.start.added)
            || !self.runs.iter().any(|r| !r.start.added)
        {
            return MovedBlocks::default();
        }
        let mut weight = vec![0; self.text.len()];
        for (text, id) in self.text {
            weight[id as usize] = text.chars().filter(|c| c.is_alphanumeric()).count();
        }
        let mut occurrences = HashMap::<[u32; SEED], [Occurrence; 2]>::new();
        for (ri, run) in self.runs.iter().enumerate() {
            for (n, seed) in run.ids.array_windows::<SEED>().enumerate() {
                let slot = &mut occurrences.entry(*seed).or_default()[run.start.added as usize];
                *slot = match slot {
                    Occurrence::None => Occurrence::One(ri, n),
                    _ => Occurrence::Many,
                };
            }
        }
        let mut taken: Vec<_> = self.runs.iter().map(|r| vec![false; r.ids.len()]).collect();
        let mut links = Vec::new();
        for old in self.runs.iter().filter(|r| !r.start.added) {
            let mut cursor = 0;
            for (at, seed) in old.ids.array_windows::<SEED>().enumerate() {
                if at < cursor {
                    continue;
                }
                let [Occurrence::One(..), Occurrence::One(ri, n)] = occurrences[seed] else {
                    continue;
                };
                let new = &self.runs[ri];
                if taken[ri][n..n + SEED].iter().any(|b| *b) {
                    continue;
                }
                let (mut a, mut b) = (at, n);
                while a > cursor && b > 0 && !taken[ri][b - 1] && old.ids[a - 1] == new.ids[b - 1] {
                    a -= 1;
                    b -= 1;
                }
                let mut len = at - a + SEED;
                while a + len < old.ids.len()
                    && b + len < new.ids.len()
                    && !taken[ri][b + len]
                    && old.ids[a + len] == new.ids[b + len]
                {
                    len += 1;
                }
                cursor = a + len;
                let meaningful = old.ids[a..cursor]
                    .iter()
                    .map(|id| weight[*id as usize])
                    .sum::<usize>();
                if meaningful < 16
                    || (old.start.file == new.start.file
                        && old.start.line + a as u32 == new.start.line + b as u32)
                {
                    continue;
                }
                taken[ri][b..b + len].fill(true);
                let (start, other) = (old.location(a), new.location(b));
                links.push(Link {
                    start,
                    other,
                    lines: len as u32,
                });
                links.push(Link {
                    start: other,
                    other: start,
                    lines: len as u32,
                });
                if links.len() >= MAX_BLOCKS * 2 {
                    break;
                }
            }
            if links.len() >= MAX_BLOCKS * 2 {
                break;
            }
        }
        links.sort_unstable_by_key(|l| l.start);
        MovedBlocks { links }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BODY: &[u8] = b"fn check() {\n    let value = 42;\n    return value;\n}\n";

    #[test]
    fn matches_real_lines_in_both_directions_and_ignores_repeated_templates() {
        let a = Location {
            file: 0,
            line: 11,
            added: false,
        };
        let b = Location {
            file: 144,
            line: 39,
            added: true,
        };
        let mut m = Builder::default();
        m.raw(a, BODY);
        m.raw(
            b,
            b"    fn check() {\r\n    let value = 42;\n        return value;\n    }\n",
        );
        let moves = m.finish();
        assert_eq!(moves.at(Location { line: 14, ..a }).unwrap().other, b);
        assert_eq!(moves.at(b).unwrap().other, a);
        assert!(moves.at(Location { line: 15, ..a }).is_none());
        assert!(moves.at(Location { line: 10, ..a }).is_none());
        assert!(moves.at(Location { file: 1, ..a }).is_none());
        let mut m = Builder::default();
        m.raw(a, BODY);
        m.raw(b, BODY);
        m.raw(Location { file: 2, ..b }, BODY);
        assert!(m.finish().links().is_empty());
    }

    #[test]
    fn rejects_punctuation_and_reindent_only_runs() {
        let a = Location {
            file: 0,
            line: 11,
            added: false,
        };
        let b = Location { added: true, ..a };
        let mut m = Builder::default();
        m.raw(a, BODY);
        m.raw(b, BODY);
        m.raw(Location { file: 7, ..a }, b"}\n}\n}\n");
        m.raw(Location { file: 8, ..b }, b"}\n}\n}\n");
        assert!(m.finish().links().is_empty());
    }
}
