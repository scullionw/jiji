//! Local review of a change, independent of any forge. Keep fingerprints,
//! never a copy of the patch. A rewritten hunk keeps a decision only if its
//! exact patch and bounded context are unique at both ends of the rewrite.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::snapshot::{SplitHunk, SplitSelection};
use crate::{BackendError, RepoBackend};

pub const HUMAN: &str = "human";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Actor {
    Human,
    Agent(String),
}

impl Actor {
    pub fn name(&self) -> Result<String, BackendError> {
        let Self::Agent(id) = self else {
            return Ok(HUMAN.into());
        };
        if id.is_empty()
            || id.len() > 80
            || !id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err(invalid(
                "Use a short, nonempty agent name with letters, digits, dots, hyphens or underscores.",
            ));
        }
        Ok(format!("agent:{id}"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Old,
    New,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    /// One-based hunk number in this file.
    pub hunk: usize,
    /// Optional absolute, one-based source line.
    pub line: Option<(Side, u32)>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum Action {
    Mark {
        path: String,
        hunk: Option<usize>,
        reviewed: bool,
    },
    Note {
        path: String,
        anchor: Option<Anchor>,
        body: String,
    },
    Resolve {
        id: u64,
        resolved: bool,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Edit {
    pub commit_id: String,
    pub version: u64,
    pub actor: Actor,
    pub action: Action,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum NoteState {
    Current,
    Moved,
    Stale,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Note {
    pub id: u64,
    pub author: String,
    pub body: String,
    pub path: String,
    pub commit_id: String,
    pub anchor: Option<Anchor>,
    pub resolved: bool,
    pub state: NoteState,
}

#[derive(Clone, Debug, Serialize)]
pub struct Hunk {
    pub number: usize,
    pub range: SplitHunk,
    pub owners: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct File {
    pub path: String,
    pub owners: Vec<String>,
    pub hunks: Vec<Hunk>,
    /// Owners who previously covered some of this file but whose
    /// selection needs attention after the latest rewrite.
    pub outdated: Vec<String>,
}

impl File {
    /// Resolve a rendered line against the original reviewable hunks.
    /// Unified context uses the new number. A split viewer supplies just
    /// the clicked column. Extra context and conflict markers have no anchor.
    pub fn line_anchor(&self, old: Option<u32>, new: Option<u32>) -> Option<Anchor> {
        let (side, line) = match (old, new) {
            (_, Some(n)) if n > 0 => (Side::New, n),
            (Some(n), _) if n > 0 => (Side::Old, n),
            _ => return None,
        };
        self.hunks.iter().find_map(|hunk| {
            let (start, count) = line_range(&hunk.range, side);
            (line >= start && line - start < count).then_some(Anchor {
                hunk: hunk.number,
                line: Some((side, line)),
            })
        })
    }

    pub fn reviewed_by(&self, owner: &str) -> bool {
        self.owners.iter().any(|s| s == owner)
    }
}

/// Compact view of one local review. File coverage and lost decisions
/// belong to the requested actor. Notes and absent paths are shared.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Progress {
    pub actor: String,
    pub commit_id: String,
    pub version: u64,
    pub files: usize,
    pub reviewed: usize,
    pub outdated: usize,
    pub missing: usize,
    pub open_notes: usize,
    pub stale_notes: usize,
    pub next_path: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct Status {
    pub commit_id: String,
    pub change_id: String,
    pub version: u64,
    pub files: Vec<File>,
    pub missing_paths: Vec<String>,
    pub notes: Vec<Note>,
}

impl Status {
    pub fn progress(&self, owner: &str) -> Progress {
        let mut progress = Progress {
            actor: owner.to_owned(),
            commit_id: self.commit_id.clone(),
            version: self.version,
            files: self.files.len(),
            missing: self.missing_paths.len(),
            ..Progress::default()
        };
        let mut first_pending = None;
        let mut first_changed = None;
        for file in &self.files {
            let reviewed = file.reviewed_by(owner);
            let changed = file.outdated.iter().any(|s| s == owner);
            progress.reviewed += usize::from(reviewed);
            progress.outdated += usize::from(changed);
            if !reviewed {
                first_pending.get_or_insert(&file.path);
                if changed {
                    first_changed.get_or_insert(&file.path);
                }
            }
        }
        progress.next_path = first_changed.or(first_pending).cloned();
        for note in self.notes.iter().filter(|note| !note.resolved) {
            progress.open_notes += 1;
            progress.stale_notes += usize::from(note.state == NoteState::Stale);
        }
        progress
    }

    pub fn reviewed(&self, owner: &str) -> usize {
        self.files.iter().filter(|f| f.reviewed_by(owner)).count()
    }

    /// File and hunk coordinates for the existing split verifier.
    pub fn selection(&self, owner: &str, reviewed: bool) -> Vec<SplitSelection> {
        self.files
            .iter()
            .filter_map(|file| {
                let selected = file.reviewed_by(owner);
                if selected || file.hunks.is_empty() {
                    return (reviewed == selected)
                        .then(|| SplitSelection::whole(file.path.clone()));
                }
                let hunks: Vec<_> = file
                    .hunks
                    .iter()
                    .filter(|h| h.owners.iter().any(|s| s == owner) == reviewed)
                    .map(|h| h.range.clone())
                    .collect();
                if hunks.is_empty() {
                    None
                } else if hunks.len() == file.hunks.len() {
                    Some(SplitSelection::whole(file.path.clone()))
                } else {
                    Some(SplitSelection {
                        path: file.path.clone(),
                        hunks: Some(hunks),
                    })
                }
            })
            .collect()
    }
}

/// Immutable review input. The desktop keeps this between clicks.
pub struct Document {
    pub(crate) workspace: PathBuf,
    pub(crate) repository: PathBuf,
    pub(crate) commit_id: String,
    pub(crate) change_id: String,
    pub(crate) files: Vec<Patch>,
}

impl Document {
    /// Identifies both sides of a file diff, including the source of a rename.
    pub fn file_identity(&self, path: &str) -> Option<&str> {
        self.files
            .iter()
            .find(|file| file.path == path)
            .map(|file| file.identity.as_str())
    }
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct Patch {
    pub path: String,
    pub identity: String,
    pub kind: String,
    pub hunks: Vec<Fingerprint>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Fingerprint {
    pub digest: String,
    pub range: SplitHunk,
    pub unique: bool,
}

#[derive(Serialize, Deserialize)]
struct Mark {
    identity: String,
    kind: String,
    whole: bool,
    hunks: Vec<Fingerprint>,
}

impl Mark {
    fn indices(&self, file: &Patch) -> BTreeSet<usize> {
        if self.identity == file.identity && self.whole {
            return (0..file.hunks.len()).collect();
        }
        if self.kind != file.kind {
            return BTreeSet::new();
        }
        let same = self.identity == file.identity;
        // Include coordinates for duplicates only within the same file version.
        let keys: BTreeSet<_> = self
            .hunks
            .iter()
            .filter(|h| same || h.unique)
            .map(|h| {
                (
                    &h.digest,
                    same.then_some((h.range.old_start, h.range.new_start)),
                )
            })
            .collect();
        file.hunks
            .iter()
            .enumerate()
            .filter_map(|(i, h)| {
                ((same || h.unique)
                    && keys.contains(&(
                        &h.digest,
                        same.then_some((h.range.old_start, h.range.new_start)),
                    )))
                .then_some(i)
            })
            .collect()
    }
}

#[derive(Serialize, Deserialize)]
struct SavedNote {
    note: Note,
    identity: String,
    kind: String,
    hunk: Option<Fingerprint>,
}

fn line_range(hunk: &SplitHunk, side: Side) -> (u32, u32) {
    match side {
        Side::Old => (hunk.old_start, hunk.old_lines),
        Side::New => (hunk.new_start, hunk.new_lines),
    }
}

impl SavedNote {
    fn at(&self, file: Option<&Patch>) -> Note {
        let mut note = self.note.clone();
        note.state = NoteState::Stale;
        let Some(file) = file else { return note };
        if file.identity == self.identity {
            note.state = NoteState::Current;
            return note;
        }
        if file.kind != self.kind {
            return note;
        }
        let (Some(old), Some(anchor)) = (&self.hunk, &mut note.anchor) else {
            return note;
        };
        if let Some((i, h)) = file
            .hunks
            .iter()
            .enumerate()
            .find(|(_, h)| old.unique && h.unique && h.digest == old.digest)
        {
            anchor.hunk = i + 1;
            if let Some((side, line)) = &mut anchor.line {
                let (start, count) = line_range(&old.range, *side);
                let Some(offset) = line.checked_sub(start).filter(|off| *off < count) else {
                    return note;
                };
                *line = line_range(&h.range, *side).0 + offset;
            }
            note.state = if self.note.anchor == note.anchor {
                NoteState::Current
            } else {
                NoteState::Moved
            };
        }
        note
    }
}

#[derive(Serialize, Deserialize)]
struct Ledger {
    schema: u32,
    change_id: String,
    version: u64,
    marks: BTreeMap<String, BTreeMap<String, Mark>>,
    notes: Vec<SavedNote>,
}

fn invalid(msg: impl Into<String>) -> BackendError {
    BackendError::MutationFailed(msg.into())
}
fn storage(error: impl std::fmt::Display) -> BackendError {
    invalid(format!("Could not use local review data: {error}"))
}

impl Ledger {
    fn status(&self, doc: &Document) -> Status {
        let by_path: BTreeMap<_, _> = doc.files.iter().map(|f| (&f.path, f)).collect();
        let files = doc
            .files
            .iter()
            .map(|file| {
                let mut owners = Vec::new();
                let mut outdated = Vec::new();
                let mut hunks: Vec<_> = file
                    .hunks
                    .iter()
                    .enumerate()
                    .map(|(i, h)| Hunk {
                        number: i + 1,
                        range: h.range.clone(),
                        owners: Vec::new(),
                    })
                    .collect();
                for (who, mark) in self.marks.get(&file.path).into_iter().flatten() {
                    let matched = mark.indices(file);
                    let exact = mark.identity == file.identity;
                    if (exact && mark.whole) || (!hunks.is_empty() && matched.len() == hunks.len())
                    {
                        owners.push(who.clone());
                    }
                    if !exact
                        && (mark.hunks.len() > matched.len()
                            || (mark.whole && (hunks.is_empty() || matched.len() < hunks.len())))
                    {
                        outdated.push(who.clone());
                    }
                    for i in matched {
                        hunks[i].owners.push(who.clone());
                    }
                }
                File {
                    path: file.path.clone(),
                    owners,
                    hunks,
                    outdated,
                }
            })
            .collect();
        let notes = self
            .notes
            .iter()
            .map(|n| n.at(by_path.get(&n.note.path).copied()))
            .collect();
        let missing_paths = self
            .marks
            .keys()
            .filter(|p| !by_path.contains_key(*p))
            .cloned()
            .collect();
        Status {
            commit_id: doc.commit_id.clone(),
            change_id: doc.change_id.clone(),
            version: self.version,
            files,
            missing_paths,
            notes,
        }
    }

    fn apply(
        &mut self,
        doc: &Document,
        edits: impl IntoIterator<Item = Edit>,
    ) -> Result<(), BackendError> {
        // A browser can return thousands of hunk decisions on one file. Match
        // the old fingerprints at most once per owner and path. A whole-file
        // edit supersedes earlier hunk decisions, in the supplied order.
        #[derive(Default)]
        struct Pending {
            whole: Option<bool>,
            hunks: BTreeMap<usize, bool>,
        }
        let mut pending: BTreeMap<(&str, String), Pending> = BTreeMap::new();
        let by_path: BTreeMap<_, _> = doc.files.iter().map(|f| (f.path.as_str(), f)).collect();
        let file_for = |path: &str| {
            by_path
                .get(path)
                .copied()
                .ok_or_else(|| invalid(format!("{path} is not in this change.")))
        };
        let index = |n: usize, len: usize| {
            n.checked_sub(1)
                .filter(|i| *i < len)
                .ok_or_else(|| invalid("Choose an available hunk, numbered from 1."))
        };
        for edit in edits {
            if edit.version != self.version || edit.commit_id != doc.commit_id {
                return Err(BackendError::StalePreview);
            }
            let who = edit.actor.name()?;
            let version = self
                .version
                .checked_add(1)
                .ok_or_else(|| invalid("Review version overflow."))?;
            match edit.action {
                Action::Mark {
                    path,
                    hunk,
                    reviewed,
                } => {
                    let file = file_for(&path)?;
                    let update = pending.entry((&file.path, who)).or_default();
                    if let Some(hunk) = hunk {
                        let i = index(hunk, file.hunks.len())?;
                        update.hunks.insert(i, reviewed);
                    } else {
                        update.hunks.clear();
                        update.whole = Some(reviewed);
                    }
                }
                Action::Note { path, anchor, body } => {
                    let file = file_for(&path)?;
                    if body.trim().is_empty() || body.len() > 65536 {
                        return Err(invalid("Enter a note of up to 64 KiB."));
                    }
                    let hunk = if let Some(anchor) = &anchor {
                        let h = &file.hunks[index(anchor.hunk, file.hunks.len())?];
                        if let Some((side, line)) = anchor.line {
                            let (start, count) = line_range(&h.range, side);
                            if line < start || line - start >= count {
                                return Err(invalid("The line is outside this side of the hunk."));
                            }
                        }
                        Some(h.clone())
                    } else {
                        None
                    };
                    let note = Note {
                        id: version,
                        author: who,
                        body,
                        path,
                        anchor,
                        commit_id: doc.commit_id.clone(),
                        resolved: false,
                        state: NoteState::Current,
                    };
                    self.notes.push(SavedNote {
                        note,
                        identity: file.identity.clone(),
                        kind: file.kind.clone(),
                        hunk,
                    });
                }
                Action::Resolve { id, resolved } => {
                    let n = self
                        .notes
                        .iter_mut()
                        .find(|n| n.note.id == id)
                        .ok_or_else(|| invalid("No review note with that ID."))?;
                    if who != HUMAN && who != n.note.author {
                        return Err(invalid("Agents can only change their own notes."));
                    }
                    n.note.resolved = resolved;
                }
            }
            self.version = version;
        }
        for ((path, who), update) in pending {
            let file = by_path[path];
            let marks = self.marks.entry(file.path.clone()).or_default();
            let mut picked = match update.whole {
                Some(true) => (0..file.hunks.len()).collect(),
                Some(false) => BTreeSet::new(),
                None => marks.get(&who).map(|m| m.indices(file)).unwrap_or_default(),
            };
            for (i, reviewed) in update.hunks {
                if reviewed {
                    picked.insert(i);
                } else {
                    picked.remove(&i);
                }
            }
            let whole = if file.hunks.is_empty() {
                update.whole == Some(true)
            } else {
                picked.len() == file.hunks.len()
            };
            if !whole && picked.is_empty() {
                marks.remove(&who);
                if marks.is_empty() {
                    self.marks.remove(path);
                }
            } else {
                marks.insert(
                    who,
                    Mark {
                        identity: file.identity.clone(),
                        kind: file.kind.clone(),
                        whole,
                        hunks: picked.into_iter().map(|i| file.hunks[i].clone()).collect(),
                    },
                );
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct ReviewStore {
    dir: PathBuf,
}

impl ReviewStore {
    pub fn new(data_dir: &Path) -> Self {
        Self {
            dir: data_dir.join("reviews"),
        }
    }

    fn location(&self, doc: &Document) -> PathBuf {
        let id = Sha256::digest(doc.repository.as_os_str().as_encoded_bytes());
        self.dir
            .join(format!("{id:x}"))
            .join(format!("{}.json", doc.change_id))
    }

    pub(crate) fn has_review(&self, doc: &Document) -> Result<bool, BackendError> {
        self.location(doc).try_exists().map_err(storage)
    }

    fn read(&self, doc: &Document) -> Result<Ledger, BackendError> {
        let bytes = match fs::read(self.location(doc)) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Ledger {
                    schema: 1,
                    change_id: doc.change_id.clone(),
                    version: 0,
                    marks: BTreeMap::new(),
                    notes: Vec::new(),
                })
            }
            Err(e) => return Err(storage(e)),
        };
        let ledger: Ledger = serde_json::from_slice(&bytes).map_err(storage)?;
        if ledger.schema != 1 || ledger.change_id != doc.change_id {
            return Err(invalid(
                "Unrecognized local review format. The original file was left intact.",
            ));
        }
        Ok(ledger)
    }

    pub fn status(&self, doc: &Document) -> Result<Status, BackendError> {
        self.read(doc).map(|l| l.status(doc))
    }

    fn lock(&self, doc: &Document) -> Result<fs::File, BackendError> {
        let dest = self.location(doc);
        let dir = dest.parent().unwrap();
        fs::create_dir_all(dir).map_err(storage)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dest.with_extension("lock"))
            .map_err(storage)?;
        lock.lock().map_err(storage)?;
        Ok(lock)
    }

    /// Keep a plan based on review state valid until the split transaction
    /// has checked the full commit and finished.
    pub fn with_version<T>(
        &self,
        doc: &Document,
        version: u64,
        apply: impl FnOnce() -> Result<T, BackendError>,
    ) -> Result<T, BackendError> {
        let _lock = self.lock(doc)?;
        if self.read(doc)?.version != version {
            return Err(BackendError::StalePreview);
        }
        apply()
    }

    /// Serialize read/modify/write between desktop, CLI and agent hosts. While
    /// holding the lock, sync the revision again and require the full commit.
    pub fn edit(
        &self,
        backend: &dyn RepoBackend,
        revision: &str,
        doc: &Document,
        edit: Edit,
    ) -> Result<Status, BackendError> {
        self.edit_many(backend, revision, doc, [edit], false)
    }

    /// Validate a whole handoff against one revision and one starting
    /// ledger version. Edits carry consecutive versions, starting with the
    /// current one. Only publish the final ledger, never a prefix.
    pub fn edit_many(
        &self,
        backend: &dyn RepoBackend,
        revision: &str,
        doc: &Document,
        edits: impl IntoIterator<Item = Edit>,
        dry_run: bool,
    ) -> Result<Status, BackendError> {
        let dest = self.location(doc);
        let dir = dest.parent().unwrap();
        let _lock = self.lock(doc)?;
        let mut ledger = self.read(doc)?;
        let before = ledger.version;
        ledger.apply(doc, edits)?;
        let (commit, change) = backend.review_identity(&doc.workspace, revision)?;
        if commit != doc.commit_id || change != doc.change_id {
            return Err(BackendError::StalePreview);
        }
        if dry_run || before == ledger.version {
            return Ok(ledger.status(doc));
        }
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(storage)?;
        temp.write_all(&serde_json::to_vec(&ledger).map_err(storage)?)
            .map_err(storage)?;
        temp.as_file().sync_all().map_err(storage)?;
        temp.persist(dest).map_err(storage)?;
        Ok(ledger.status(doc))
    }
}
