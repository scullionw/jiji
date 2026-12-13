//! Off-screen files need exact totals and candidate moved lines, but no
//! context, intraline spans or syntax. Keep the raw runs independent of
//! file position. A new edit or rename elsewhere can change the indices.

use super::*;

pub(in crate::jj::diff) struct Summary {
    pub(super) stat: DiffStat,
    runs: Vec<Run>,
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
        }
    }

    pub(in crate::jj::diff) fn bytes(&self) -> usize {
        size_of::<Self>()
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
        let indexable = moves && left.len().max(right.len()) <= MAX_DIFF_FILE_BYTES;
        let diff = jj_lib::diff_presentation::diff_by_line([left, right], mode);
        let mut count = [0u32; 2];
        let mut number = [1, 1];
        let mut runs = Vec::new();
        for hunk in diff.hunks() {
            let changed = hunk.kind == DiffHunkKind::Different;
            if !changed && !indexable {
                continue;
            }
            for (i, side) in hunk.contents.into_iter().enumerate() {
                let n = count_lines(side);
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
        }
    }
}

fn count_lines(bytes: &[u8]) -> u32 {
    memchr::memchr_iter(b'\n', bytes).count() as u32
        + u32::from(bytes.last().is_some_and(|&b| b != b'\n'))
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
        let (left, right, _permit) = match blobs.pair(self.inputs.repo.store(), entry, true)? {
            Pair::Files(left, right, permit) => (left, right, permit),
            Pair::TooLarge => return Ok(Arc::new(Summary::plain(DiffStat::Unavailable))),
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
                count_lines(bytes.as_bytes()) as usize,
                bytes.split_inclusive('\n').count()
            );
        }
    }
}
