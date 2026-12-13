//! Read ordinary immutable Git file pairs directly. The generic reader
//! materializes a full blob under the backend's lock and then copies it
//! out of an async reader. A per-worker gix handle lets independent reads
//! overlap and lets us check the size before allocating a large buffer.
//! Keep every other value (including conflicts and symlinks), and every
//! other backend, on jj's normal materialization path.

use std::cell::OnceCell;
use std::sync::MutexGuard;

use jj_lib::diff_presentation::FileContent;

use super::*;

#[derive(Default)]
pub(super) struct Blobs {
    git: OnceCell<Option<gix::Repository>>,
}

pub(super) enum Pair {
    General,
    TooLarge,
    Files(GitDiffPart, GitDiffPart, Option<MutexGuard<'static, ()>>),
}

#[derive(Clone, Copy)]
struct Blob {
    id: gix::ObjectId,
    executable: bool,
}

impl Blob {
    fn resolve(value: &MergedTreeValue) -> Option<Option<Self>> {
        match value.as_resolved()? {
            None => Some(None),
            Some(TreeValue::File { id, executable, .. }) => Some(Some(Self {
                id: gix::ObjectId::try_from(id.as_bytes()).ok()?,
                executable: *executable,
            })),
            Some(_) => None,
        }
    }

    fn read(git: &gix::Repository, blob: Option<Self>) -> Result<GitDiffPart, BackendError> {
        let Some(blob) = blob else {
            return Ok(GitDiffPart {
                mode: None,
                hash: "0000000000".into(),
                content: FileContent {
                    is_binary: false,
                    contents: Default::default(),
                },
            });
        };
        let data = git
            .find_object(blob.id)
            .map_err(snapshot_err)?
            .try_into_blob()
            .map_err(snapshot_err)?
            .take_data();
        Ok(GitDiffPart {
            mode: Some(if blob.executable { "100755" } else { "100644" }),
            hash: blob.id.to_hex_with_len(10).to_string(),
            content: FileContent {
                is_binary: jj_lib::file_util::is_binary(&data),
                contents: data.into(),
            },
        })
    }
}

impl Blobs {
    pub(super) fn pair(
        &self,
        store: &Store,
        entry: &Entry,
        background: bool,
    ) -> Result<Pair, BackendError> {
        let (Some(old), Some(new)) = (
            Blob::resolve(&entry.values.before),
            Blob::resolve(&entry.values.after),
        ) else {
            return Ok(Pair::General);
        };
        let Some(git) = self.git.get_or_init(|| git::get_git_repo(store).ok()) else {
            return Ok(Pair::General);
        };
        let mut largest = 0;
        for blob in [old, new].into_iter().flatten() {
            let header = git.find_header(blob.id).map_err(snapshot_err)?;
            largest = largest.max(header.size());
            if largest > EXPANDED_BYTES as u64 {
                return Ok(Pair::TooLarge);
            }
        }
        // Only one background worker at a time can allocate and diff
        // expanded blobs. Never block a foreground page on this lock.
        static LARGE: Mutex<()> = Mutex::new(());
        let permit = (background && largest > MAX_DIFF_FILE_BYTES as u64)
            .then(|| LARGE.lock().unwrap_or_else(|e| e.into_inner()));
        Ok(Pair::Files(
            Blob::read(git, old)?,
            Blob::read(git, new)?,
            permit,
        ))
    }
}
