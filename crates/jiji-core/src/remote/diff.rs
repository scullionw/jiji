//! Send one initial window with the path index. Keep pinned readers on
//! the host and recover an evicted reader from the original jj operation.
//! Search sends neither its query nor a round trip for every small file.
use std::collections::VecDeque;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, OnceLock,
};

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::jj::{DiffSession, DiffStat};
use crate::moves::MovedBlocks;
use crate::reader::{initial_end, Reader};
use crate::review::{Document, Patch};
use crate::snapshot::{ChangeDiff, FileDiff, FileDiffContent};
use crate::{JjBackend, RepoBackend};

use super::{failed, wire::reply, Hub, Result};

#[derive(Clone, Serialize, Deserialize, PartialEq)]
pub(super) struct Spec {
    operation: String,
    from: Option<String>,
    to: String,
    whitespace: bool,
}

#[derive(Serialize, Deserialize)]
pub(super) enum Action {
    First,
    Page(Range<usize>, bool),
    Batch(usize, bool),
    Index,
    Fingerprints,
}

#[derive(Default)]
pub(super) struct Readers(VecDeque<(Spec, Arc<DiffSession>)>);

impl Readers {
    pub fn dispatch(
        &mut self,
        backend: &JjBackend,
        root: &Path,
        (spec, action): (Spec, Action),
    ) -> Result<Vec<u8>> {
        let reader = match self.0.iter().position(|(key, _)| key == &spec) {
            Some(pos) => self.0.remove(pos).unwrap().1,
            None => {
                let session = backend
                    .diff_session(
                        root,
                        &spec.operation,
                        spec.from.as_deref(),
                        &spec.to,
                        spec.whitespace,
                    )?
                    .ok_or_else(|| failed("The host could not open the comparison."))?;
                DiffSession::resolve_renames(&session)?
            }
        };
        self.0.push_front((spec, reader.clone()));
        self.0.truncate(8);
        let cancel = AtomicBool::new(false);
        let n = reader.file_count();
        match action {
            Action::First => reply(
                reader
                    .page(0..initial_end(n, false), false, &cancel)?
                    .unwrap(),
            ),
            Action::Page(range, expanded) => reply(reader.page(range, expanded, &cancel)?.unwrap()),
            Action::Batch(at, expanded) => {
                if at >= n {
                    return Err(failed("The file is outside this comparison."));
                }
                let end = n.min(at + if expanded { 1 } else { 64 });
                let page = reader.page(at..end, expanded, &cancel)?.unwrap();
                let mut files = Vec::new();
                for file in page.files.into_iter().skip(at).take(end - at) {
                    if !files.is_empty()
                        && matches!(
                            file.content,
                            FileDiffContent::Omitted
                                | FileDiffContent::Text {
                                    truncated: true,
                                    ..
                                }
                                | FileDiffContent::Conflict {
                                    truncated: true,
                                    ..
                                }
                        )
                    {
                        break;
                    }
                    files.push(file);
                }
                reply(files)
            }
            Action::Index => {
                let empty = ChangeDiff {
                    id: String::new(),
                    from: None,
                    files: vec![],
                    truncated: false,
                };
                reader.index_moves(&empty, &cancel)?;
                let stats: Vec<_> = (0..n)
                    .map(|i| reader.known_stat(i).unwrap_or(DiffStat::Unavailable))
                    .collect();
                reply((stats, reader.moves().map(Arc::as_ref)))
            }
            Action::Fingerprints => {
                let doc = DiffSession::review_document(&reader, &cancel)?.unwrap();
                reply((doc.repository, doc.commit_id, doc.change_id, doc.files))
            }
        }
    }
}

struct RemoteReader {
    hub: Hub,
    key: PathBuf,
    spec: Spec,
    paths: Vec<String>,
    first: Mutex<Option<ChangeDiff>>,
    batch: Mutex<VecDeque<(usize, FileDiff)>>,
    index: OnceLock<(Vec<DiffStat>, Arc<MovedBlocks>)>,
}

pub(super) fn open(
    hub: &Hub,
    key: &Path,
    op: &str,
    from: Option<&str>,
    to: &str,
    whitespace: bool,
) -> Result<Arc<dyn Reader>> {
    let spec = Spec {
        operation: op.to_owned(),
        from: from.map(String::from),
        to: to.to_owned(),
        whitespace,
    };
    let first: ChangeDiff = hub
        .connection(key)?
        .wire
        .call("diff", (&spec, Action::First), None)?;
    Ok(Arc::new(RemoteReader {
        hub: hub.clone(),
        key: key.to_owned(),
        spec,
        paths: first.files.iter().map(|file| file.path.clone()).collect(),
        first: Mutex::new(Some(first)),
        batch: Mutex::new(VecDeque::new()),
        index: OnceLock::new(),
    }))
}

impl RemoteReader {
    fn request<T: DeserializeOwned>(&self, action: Action) -> Result<T> {
        self.hub
            .connection(&self.key)?
            .wire
            .call("diff", (&self.spec, action), None)
    }
}

impl Reader for RemoteReader {
    fn file_count(&self) -> usize {
        self.paths.len()
    }

    fn path(&self, index: usize) -> Option<&str> {
        self.paths.get(index).map(String::as_str)
    }

    fn known_stat(&self, index: usize) -> Option<DiffStat> {
        self.index.get()?.0.get(index).copied()
    }

    fn moves(&self) -> Option<&Arc<MovedBlocks>> {
        Some(&self.index.get()?.1)
    }

    fn renames_pending(&self) -> bool {
        false
    }

    fn resolve_renames(self: Arc<Self>) -> Result<Arc<dyn Reader>> {
        Ok(self)
    }

    fn file(&self, index: usize, expanded: bool) -> Result<FileDiff> {
        let mut batch = self.batch.lock().unwrap();
        if !expanded {
            if let Some(pos) = batch.iter().position(|(i, _)| *i == index) {
                return Ok(batch.remove(pos).unwrap().1);
            }
        }
        let files: Vec<FileDiff> = self.request(Action::Batch(index, expanded))?;
        if files
            .iter()
            .enumerate()
            .any(|(i, f)| self.path(index.saturating_add(i)) != Some(&f.path))
        {
            return Err(failed("The host returned a different file."));
        }
        let mut files = files.into_iter();
        let file = files
            .next()
            .ok_or_else(|| failed("Missing file on host."))?;
        batch.clear();
        if !expanded {
            batch.extend((index + 1..).zip(files));
        }
        Ok(file)
    }

    fn page(
        &self,
        range: Range<usize>,
        expanded: bool,
        cancel: &AtomicBool,
    ) -> Result<Option<ChangeDiff>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if !expanded && range == (0..initial_end(self.file_count(), false)) {
            if let Some(first) = self.first.lock().unwrap().take() {
                return Ok(Some(first));
            }
        }
        let page: ChangeDiff = self.request(Action::Page(range, expanded))?;
        if !self.paths.iter().eq(page.files.iter().map(|f| &f.path)) {
            return Err(failed(
                "The remote comparison changed. Refresh the workspace.",
            ));
        }
        Ok((!cancel.load(Ordering::Relaxed)).then_some(page))
    }

    fn index_moves(&self, _: &ChangeDiff, cancel: &AtomicBool) -> Result<()> {
        if !cancel.load(Ordering::Relaxed) && self.index.get().is_none() {
            let (stats, moves): (Vec<DiffStat>, Option<MovedBlocks>) =
                self.request(Action::Index)?;
            let moves = moves.unwrap_or_default();
            if stats.len() != self.paths.len()
                || moves.links().iter().any(|link| {
                    [link.start, link.other].iter().any(|loc| {
                        loc.file >= self.paths.len() || loc.line.checked_add(link.lines).is_none()
                    })
                })
            {
                return Err(failed("Invalid file index on the host."));
            }
            let _ = self.index.set((stats, Arc::new(moves)));
        }
        Ok(())
    }

    fn review_document(self: Arc<Self>, cancel: &AtomicBool) -> Result<Option<Document>> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let connection = self.hub.connection(&self.key)?;
        let (shared, commit_id, change_id, files): (String, String, String, Vec<Patch>) =
            self.request(Action::Fingerprints)?;
        // The change ID becomes a filename in the local ledger. Never use
        // unvalidated path components supplied by a remote process.
        if change_id.len() != 32
            || !change_id.bytes().all(|b| (b'k'..=b'z').contains(&b))
            || !self.paths.iter().eq(files.iter().map(|file| &file.path))
        {
            return Err(failed("Invalid review identity on the host."));
        }
        Ok((!cancel.load(Ordering::Relaxed)).then(|| Document {
            workspace: self.key.clone(),
            repository: PathBuf::from(format!("ssh://{}/{}", connection.endpoint.host, shared)),
            commit_id,
            change_id,
            files,
        }))
    }
}
