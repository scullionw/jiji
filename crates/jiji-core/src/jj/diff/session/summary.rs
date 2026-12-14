//! Off-screen files need exact totals and candidate moved lines, but no
//! context, intraline spans or syntax. Keep the raw runs independent of
//! file position. A new edit or rename elsewhere can change the indices.

use super::*;
use jj_lib::diff::DiffHunkRange;

/// Keep only small indices. The shared LRU also charges for these bytes.
const MAX_RANGES: usize = 4096;

pub(in crate::jj::diff) struct Summary {
    pub(super) stat: DiffStat,
    runs: Vec<Run>,
    pub(super) ranges: Option<Box<[DiffHunkRange]>>,
}

struct Run {
    added: bool,
    line: u32,
    bytes: Box<[u8]>,
}

impl Summary {
    fn plain(stat: DiffStat) -> Self {
        Self {
            stat,
            runs: Vec::new(),
            ranges: None,
        }
    }

    pub(in crate::jj::diff) fn bytes(&self) -> usize {
        size_of::<Self>()
            + self.ranges.as_deref().map_or(0, size_of_val)
            + self.runs.capacity() * size_of::<Run>()
            + self.runs.iter().map(|run| run.bytes.len()).sum::<usize>()
    }

    pub(super) fn collect_moves(&self, index: usize, builder: &mut MoveBuilder) {
        for run in &self.runs {
            builder.raw(
                Location {
                    file: index,
                    added: run.added,
                    line: run.line,
                },
                &run.bytes,
            );
        }
    }

    fn text(left: &[u8], right: &[u8], mode: &LineCompareMode, moves: bool) -> Self {
        if left.len().max(right.len()) > EXPANDED_BYTES {
            return Self::plain(DiffStat::Unavailable);
        }
        if let Some(edit) = hunks::sparse::at_most_one(left, right, *mode) {
            // A single changed line cannot form a moved block.
            let stat = DiffStat::Text {
                added: u32::from(!edit.new.is_empty()),
                removed: u32::from(!edit.old.is_empty()),
            };
            let ranges = (left.len().max(right.len()) > MAX_DIFF_FILE_BYTES)
                .then(|| edit.ranges().collect());
            return Self {
                stat,
                ranges,
                runs: Vec::new(),
            };
        }
        let indexable = moves && left.len().max(right.len()) <= MAX_DIFF_FILE_BYTES;
        let diff = jj_lib::diff_presentation::diff_by_line([left, right], mode);
        // Ordinary pages cache their rendered content. Large text files
        // start with a size notice, so retain only the exact boundaries
        // from the counts pass. No file bytes are kept for these entries.
        let ranges = if left.len().max(right.len()) > MAX_DIFF_FILE_BYTES {
            let parts: Vec<_> = diff.hunk_ranges().take(MAX_RANGES + 1).collect();
            (parts.len() <= MAX_RANGES).then(|| parts.into_boxed_slice())
        } else {
            None
        };
        let mut count = [0u32; 2];
        let mut number = [1, 1];
        let mut runs = Vec::new();
        for hunk in diff.hunks() {
            let changed = hunk.kind == DiffHunkKind::Different;
            if !changed && !indexable {
                continue;
            }
            for (i, side) in hunk.contents.into_iter().enumerate() {
                let n = hunks::count_lines(side) as u32;
                if changed {
                    count[i] += n;
                    if indexable && n >= 3 {
                        runs.push(Run {
                            added: i == 1,
                            line: number[i],
                            bytes: side.to_vec().into_boxed_slice(),
                        });
                    }
                }
                number[i] += n;
            }
        }
        Self {
            stat: DiffStat::Text {
                added: count[1],
                removed: count[0],
            },
            runs,
            ranges,
        }
    }
}

impl DiffSession {
    #[cfg(test)]
    pub(in crate::jj) fn has_cached_summary(&self, index: usize) -> bool {
        self.file_key(&self.entries[index])
            .is_some_and(|(cache, key)| cache.summary(&key).is_some())
    }

    pub(super) fn read_summary(
        &self,
        entry: &Entry,
        moves: bool,
        blobs: &Blobs,
        shared: Option<(&FileCache, Key)>,
    ) -> Result<Arc<Summary>, BackendError> {
        let (left, right, _permit) = match blobs.pair(&self.inputs, entry, ReadFor::Summary)? {
            Pair::Files(left, right, permit) => (left, right, permit),
            Pair::TooLarge(_) => return Ok(Arc::new(Summary::plain(DiffStat::Unavailable))),
            Pair::General => {
                let sides = self.materialize(entry)?;
                let options = self.options();
                let left = git_diff_part(entry.path.source(), sides.before, &options)
                    .block_on()
                    .map_err(snapshot_err)?;
                let right = git_diff_part(entry.path.target(), sides.after, &options)
                    .block_on()
                    .map_err(snapshot_err)?;
                (left, right, None)
            }
        };
        let summary = if left.content.is_binary || right.content.is_binary {
            Summary::plain(DiffStat::Binary)
        } else {
            Summary::text(
                &left.content.contents,
                &right.content.contents,
                &self.inputs.mode,
                moves || shared.is_some(),
            )
        };
        let summary = Arc::new(summary);
        if let Some((cache, key)) = shared {
            cache.save_summary(key, summary.clone());
        }
        Ok(summary)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_empty_and_unterminated_lines_as_the_rendered_diff_does() {
        for bytes in ["", "\n", "\r\n\r\n", "abc", "a\nb\n", "a\nb\nc", "é🇨🇦\n\r"] {
            assert_eq!(
                hunks::count_lines(bytes.as_bytes()),
                bytes.split_inclusive('\n').count()
            );
        }
    }
}
