//! Exact review anchors from the same byte-level hunks used to split a
//! change. Include terminal newlines and unmodified context, omit offsets.
use jj_lib::content_hash::blake2b_hash;
use sha2::{Digest, Sha256};
use crate::review::{Document, Fingerprint, Patch};
use super::*;

fn kind(value: &MergedTreeValue) -> u8 {
    match value.as_resolved() {
        Some(None) => 0,
        Some(Some(TreeValue::File {
            executable: false, ..
        })) => 1,
        Some(Some(TreeValue::File {
            executable: true, ..
        })) => 2,
        _ => 3,
    }
}

fn key(h: &hunks::LineHunk<'_>) -> Fingerprint {
    let mut hash = Sha256::new();
    for (kind, line) in &h.lines {
        hash.update([match kind {
            DiffLineKind::Added => b'+',
            DiffLineKind::Removed => b'-',
            DiffLineKind::Context => b' ',
        }]);
        hash.update((line.len() as u64).to_le_bytes());
        hash.update(line);
    }
    Fingerprint {
        digest: format!("{:x}", hash.finalize()),
        unique: true,
        range: SplitHunk {
            old_start: h.left_line_range.start as u32 + 1,
            new_start: h.right_line_range.start as u32 + 1,
            old_lines: h.left_line_range.len() as u32,
            new_lines: h.right_line_range.len() as u32,
            lines: None,
        },
    }
}

impl DiffSession {
    /// A review is always of one revision against its actual parent tree.
    /// A cancelled preparation never exposes a partial list of decisions.
    pub fn review_document(
        self: &Arc<Self>,
        cancel: &AtomicBool,
    ) -> Result<Option<Document>, BackendError> {
        if self.inputs.from.is_some() || self.inputs.mode != LineCompareMode::Exact {
            return Err(BackendError::MutationFailed(
                "Review this change against its parent with whitespace shown.".into(),
            ));
        }
        let reader = self.resolve_renames()?;
        let (root, _) =
            reader.inputs.cache.as_ref().ok_or_else(|| {
                BackendError::OpenFailed("No workspace for this review.".to_string())
            })?;
        let loader = DefaultWorkspaceLoaderFactory
            .create(root)
            .map_err(snapshot_err)?;
        let blobs = Blobs::default();
        let mut files = Vec::with_capacity(reader.entries.len());
        for entry in &reader.entries {
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            files.push(reader.review_patch(entry, &blobs)?);
        }
        Ok(Some(Document {
            workspace: root.to_path_buf(),
            repository: loader.repo_path().canonicalize().map_err(snapshot_err)?,
            commit_id: reader.commit_id(),
            change_id: reader.change_id(),
            files,
        }))
    }

    fn review_patch(&self, entry: &Entry, blobs: &Blobs) -> Result<Patch, BackendError> {
        let before = &entry.values.before;
        let after = &entry.values.after;
        let source = entry.path.source();
        let target = entry.path.target();
        let path = target.as_internal_file_string().to_owned();
        let mut meta = Sha256::new();
        meta.update([kind(before), kind(after)]);
        meta.update(source.as_internal_file_string().as_bytes());
        let class = format!("{:x}", meta.clone().finalize());
        meta.update(blake2b_hash(before.as_slice()));
        meta.update(blake2b_hash(after.as_slice()));
        let mut file = Patch {
            path,
            identity: format!("{:x}", meta.finalize()),
            kind: class,
            hunks: Vec::new(),
        };
        if kind(before) == 3 || kind(after) == 3 {
            return Ok(file);
        }
        // The Git backend returns an already materialized reader. Limiting
        // the subsequent copy alone would still inflate a multi-GiB blob.
        let (old, new): (Vec<u8>, Vec<u8>) =
            match blobs.pair(&self.inputs, entry, ReadFor::Review)? {
                Pair::TooLarge => return Ok(file),
                Pair::Files(left, right, _) => {
                    (left.content.contents.into(), right.content.contents.into())
                }
                Pair::General => {
                    let ((_, old), (_, new)) = async {
                        futures::try_join!(
                            hunks::split_file_side(&self.inputs.before, source, before.clone()),
                            hunks::split_file_side(&self.inputs.after, target, after.clone()),
                        )
                    }
                    .block_on()?;
                    (old, new)
                }
            };
        if [&old, &new]
            .iter()
            .any(|v| v.len() > MAX_DIFF_FILE_BYTES || v.contains(&0))
        {
            return Ok(file);
        }
        let hunks =
            hunks::limited_line_hunks(&old, &new, LineCompareMode::Exact, MAX_DIFF_TOTAL_LINES + 1);
        if hunks.iter().map(|h| h.lines.len()).sum::<usize>() > MAX_DIFF_TOTAL_LINES {
            return Ok(file);
        }
        file.hunks = hunks.iter().map(key).collect();
        let mut seen = HashMap::new();
        for i in 0..file.hunks.len() {
            if let Some(prior) = seen.insert(file.hunks[i].digest.clone(), i) {
                file.hunks[prior].unique = false;
                file.hunks[i].unique = false;
            }
        }
        Ok(file)
    }
}
