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

/// Header and body lookups each open and inflate a loose object. Read
/// small loose blobs in one pass with gix's allocation cap. Only try this
/// on sides where the first header was loose. The normal database handles
/// packs, alternates, replacements and custom allocation limits.
pub(super) struct Loose(gix::odb::loose::Store);

impl Loose {
    pub(super) fn for_header(
        git: &gix::Repository,
        header: &gix::odb::find::Header,
    ) -> Option<Self> {
        let db = git.objects.store_ref();
        let config = git.config_snapshot();
        if !matches!(header, gix::odb::find::Header::Loose { .. })
            || db.replacements().next().is_some()
            || git.objects.num_objects_in_memory() > 0
            || config.string("gitoxide.objects.allocLimit").is_some()
            || config
                .string("gitoxide.objects.allocLimitIfReducedTrust")
                .is_some()
        {
            return None;
        }
        Some(Self(gix::odb::loose::Store::at_opts(
            db.path(),
            git.object_hash(),
            gix::odb::loose::Options {
                alloc_limit_bytes: Some(MAX_DIFF_FILE_BYTES),
                ..Default::default()
            },
        )))
    }

    pub(super) fn read(&self, id: gix::ObjectId) -> Option<Vec<u8>> {
        let mut data = Vec::new();
        let blob = self.0.try_find(&id, &mut data).ok()??;
        // A repack can leave two copies. Verify that even an old loose
        // copy supplies exactly the requested object, or consult the ODB.
        if blob.kind != gix::objs::Kind::Blob
            || gix::objs::compute_hash(id.kind(), blob.kind, blob.data).ok()? != id
        {
            return None;
        }
        Some(data)
    }
}

#[derive(Default)]
pub(super) struct Blobs {
    git: OnceCell<Option<gix::Repository>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadFor {
    Page,
    Summary,
    Review,
}

pub(super) enum Pair {
    General,
    TooLarge([Option<u64>; 2]),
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

    fn read(
        git: &gix::Repository,
        blob: Option<Self>,
        loose: Option<Vec<u8>>,
    ) -> Result<GitDiffPart, BackendError> {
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
        let data = match loose {
            Some(data) => data,
            None => git.find_blob(blob.id).map_err(snapshot_err)?.take_data(),
        };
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
        inputs: &Inputs,
        entry: &Entry,
        purpose: ReadFor,
    ) -> Result<Pair, BackendError> {
        let (Some(old), Some(new)) = (
            Blob::resolve(&entry.values.before),
            Blob::resolve(&entry.values.after),
        ) else {
            return Ok(Pair::General);
        };
        let Some(git) = self
            .git
            .get_or_init(|| git::get_git_repo(inputs.repo.store()).ok())
        else {
            return Ok(Pair::General);
        };
        // Review marks on oversized files use the exact tree values.
        // They never need the larger preview or line-count allowance.
        let limit = match purpose {
            ReadFor::Page | ReadFor::Summary => EXPANDED_BYTES,
            ReadFor::Review => MAX_DIFF_FILE_BYTES,
        };
        let mut largest = 0;
        let mut sizes = [None, None];
        let mut bodies = [None, None];
        for (index, file) in [old, new].into_iter().enumerate() {
            let Some(blob) = file else { continue };
            let side = &inputs.loose[index];
            // Once the first side is over budget only the other size
            // matters. Never load the other body just to show metadata.
            if let Some(data) = side
                .get()
                .filter(|_| largest <= limit as u64)
                .and_then(Option::as_ref)
                .and_then(|db| db.read(blob.id))
            {
                sizes[index] = Some(data.len() as u64);
                bodies[index] = Some(data);
                continue;
            }
            let header = git.find_header(blob.id).map_err(snapshot_err)?;
            side.get_or_init(|| Loose::for_header(git, &header));
            sizes[index] = Some(header.size());
            largest = largest.max(header.size());
            if largest > limit as u64 && purpose != ReadFor::Page {
                break;
            }
        }
        if largest > limit as u64 {
            return Ok(Pair::TooLarge(sizes));
        }
        // Only one background worker at a time can allocate and diff
        // expanded blobs. Never block a foreground page on this lock.
        static LARGE: Mutex<()> = Mutex::new(());
        let permit = (purpose == ReadFor::Summary && largest > MAX_DIFF_FILE_BYTES as u64)
            .then(|| LARGE.lock().unwrap_or_else(|e| e.into_inner()));
        let [left, right] = bodies;
        Ok(Pair::Files(
            Blob::read(git, old, left)?,
            Blob::read(git, new, right)?,
            permit,
        ))
    }
}
