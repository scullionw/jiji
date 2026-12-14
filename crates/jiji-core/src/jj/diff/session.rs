//! An immutable index of tree entries. No file contents are read to build it.
//! A read keeps the actual before/after values, even for a synthetic
//! interdiff base, so changing the working copy cannot retarget a later page.

use std::ops::Range;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};

use jj_lib::conflicts::materialize_tree_value;

use super::session_cache::{FileCache, Key};
use super::*;

use crate::moves::{Builder as MoveBuilder, Location, MovedBlocks};

mod blobs;
mod renames;
mod review;
mod scan;
mod summary;
use blobs::{Blobs, Pair, ReadFor};
pub(super) use summary::Summary;

const DEFER_COPY_PAIRS: usize = 10_000;
// Defer smaller searches too if we can already display the first hunk.
const DEFER_WITH_FIRST_FILE: usize = 32;
/// Larger inputs are only read after an explicit single-file request.
/// The edit verifier keeps its ordinary limits.
const EXPANDED_BYTES: usize = 16 << 20;
const EXPANDED_LINES: usize = 100_000;

/// Share the immutable view of a single operation across neighboring reads.
/// Never consult this cache for a refresh, an unpinned read, or a write.
#[derive(Default)]
pub(in crate::jj) struct ReadCache {
    repository: Mutex<Option<(PathBuf, Arc<ReadonlyRepo>)>>,
    files: Arc<FileCache>,
}

impl ReadCache {
    #[cfg(test)]
    pub(in crate::jj) fn size(&self) -> (usize, usize) {
        self.files.size()
    }

    /// The graph already owns the exact immutable repository needed for
    /// its first diff. Keep just one pin across all workspaces. A raced
    /// eviction only costs a reload at the requested operation.
    pub(in crate::jj) fn remember(&self, path: &Path, repo: Arc<ReadonlyRepo>) {
        let mut guard = self.repository.lock().unwrap();
        // A refresh with no edits often loads a second handle to the
        // same operation. Preserve the first handle's warm tree indexes.
        if guard
            .as_ref()
            .is_some_and(|(root, cached)| root == path && cached.op_id() == repo.op_id())
        {
            return;
        }
        let old = guard.replace((path.to_owned(), repo));
        // Dropping a repo can close many files. Release the mutex first.
        drop(guard);
        drop(old);
    }

    pub(in crate::jj) fn pinned(&self, path: &Path, op: &str) -> Option<Arc<ReadonlyRepo>> {
        let guard = self.repository.lock().unwrap();
        let (root, repo) = guard.as_ref()?;
        if short_operation_id(repo.op_id()) != op {
            return None;
        }
        if root == path {
            return Some(repo.clone());
        }
        // jj records the resolved workspace root. A CLI or temporary
        // directory can use an alias such as /var on macOS. Resolve the
        // supplied path on each mismatch, outside the lock, so a retargeted
        // symlink cannot keep referring to the earlier checkout.
        let (root, repo) = (root.clone(), repo.clone());
        drop(guard);
        (crate::canonicalize_path(path).ok()? == root).then_some(repo)
    }

    pub(in crate::jj) fn at_operation(
        &self,
        backend: &JjBackend,
        path: &Path,
        op: &str,
    ) -> Result<Arc<ReadonlyRepo>, BackendError> {
        if let Some(repo) = self.pinned(path, op) {
            return Ok(repo);
        }
        let (workspace, mut repo) = backend.load_repo_at_head(path)?;
        if short_operation_id(repo.op_id()) != op {
            let operation = resolve_operation(&repo, op)?;
            repo = repo
                .loader()
                .load_at(&operation)
                .block_on()
                .map_err(snapshot_err)?;
        }
        self.remember(workspace.workspace_root(), repo.clone());
        Ok(repo)
    }
}

/// Counts refer to complete text changes. A binary contributes no lines.
/// A conflict has no single text result to count.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum DiffStat {
    Text { added: u32, removed: u32 },
    Binary,
    Unavailable,
}

struct Inputs {
    // Per side, since a checkout often has a packed base and loose edits.
    loose: [OnceLock<Option<blobs::Loose>>; 2],
    cache: Option<(Arc<Path>, Arc<FileCache>)>,
    repo: Arc<ReadonlyRepo>,
    to: Commit,
    before: MergedTree,
    after: MergedTree,
    sources: Vec<CommitId>,
    id: String,
    from: Option<String>,
    mode: LineCompareMode,
}

struct Entry {
    path: CopiesTreeDiffEntryPath,
    values: MergeDiff<MergedTreeValue>,
    inherited: bool,
    stat: OnceLock<DiffStat>,
}

impl Entry {
    fn metadata(&self) -> ChangedFile {
        let (status, renamed_from) = entry_status(
            &self.path,
            self.values.before.is_absent(),
            self.values.after.is_absent(),
        );
        ChangedFile {
            path: self.path.target().as_internal_file_string().to_owned(),
            status,
            renamed_from,
            has_conflict: !self.values.after.is_resolved(),
        }
    }
}

enum Pairing {
    Ready,
    HeadersOnly,
    StableFirstFile,
}

pub struct DiffSession {
    inputs: Arc<Inputs>,
    entries: Vec<Entry>,
    pairing: Pairing,
    moves: OnceLock<Arc<MovedBlocks>>,
}

fn copy_weight(r: &jj_lib::backend::CopyRecord) -> usize {
    512 + 3 * (r.source.as_internal_file_string().len() + r.target.as_internal_file_string().len())
}

impl DiffSession {
    pub(in crate::jj) fn open(
        repo: &Arc<ReadonlyRepo>,
        from: Option<&str>,
        id: &str,
        mode: LineCompareMode,
        comparison: Comparison,
        shared: Option<(&Path, &ReadCache)>,
    ) -> Result<Self, BackendError> {
        let to = resolve_change_commit(repo, id)?;
        let (before, sources) = if let Some(from) = from {
            let from = resolve_change_commit(repo, from)?;
            let edits = match comparison {
                Comparison::Trees => false,
                Comparison::Edits => true,
                Comparison::Workbench => from.change_id() == to.change_id(),
            };
            if edits && from.parent_ids() != to.parent_ids() {
                // The old commit's copy records don't describe this synthetic base.
                (
                    rebase_to_dest_parent(repo.index(), &[from], &to)
                        .block_on()
                        .map_err(snapshot_err)?,
                    Vec::new(),
                )
            } else {
                (from.tree(), vec![from.id().clone()])
            }
        } else {
            (
                to.parent_tree(repo.index())
                    .block_on()
                    .map_err(snapshot_err)?,
                to.parent_ids().to_vec(),
            )
        };
        let inputs = Arc::new(Inputs {
            loose: Default::default(),
            cache: shared.map(|(path, cache)| (path.into(), cache.files.clone())),
            repo: repo.clone(),
            after: to.tree(),
            to,
            before,
            sources,
            id: id.to_owned(),
            from: from.map(str::to_owned),
            mode,
        });
        if shared.is_some() && !inputs.sources.is_empty() {
            if let Some(copies) = Self::cached_copies(&inputs) {
                let entries = Self::index(&inputs, &copies)?;
                return Ok(Self {
                    inputs,
                    entries,
                    pairing: Pairing::Ready,
                    moves: OnceLock::new(),
                });
            }
            let entries = Self::index(&inputs, &CopyRecords::default())?;
            let adds = entries
                .iter()
                .filter(|e| e.values.before.is_absent())
                .count();
            let pairs = adds.saturating_mul(entries.len().saturating_sub(adds));
            // A single new file can make gix compare it to dozens of
            // modified sources. If the first modification is independent
            // of that work, show its exact hunks while matching the rest.
            let pairing = if adds == 0 {
                Pairing::Ready
            } else if pairs >= DEFER_WITH_FIRST_FILE && Self::stable_first(&inputs, &entries[0]) {
                Pairing::StableFirstFile
            } else if pairs > DEFER_COPY_PAIRS {
                Pairing::HeadersOnly
            } else {
                return Self::paired(inputs);
            };
            return Ok(Self {
                inputs,
                entries,
                pairing,
                moves: OnceLock::new(),
            });
        }
        Self::paired(inputs)
    }

    /// In the Git backend a copy can use a modified file as a source,
    /// but the destination is always an addition. With just one real
    /// tree pair, matching cannot remove or retarget a modification.
    /// Exclude merges, conflicts, type changes and synthetic bases.
    fn stable_first(inputs: &Inputs, first: &Entry) -> bool {
        let regular =
            |v: &MergedTreeValue| matches!(v.as_resolved(), Some(Some(TreeValue::File { .. })));
        inputs.sources.len() == 1
            && !first.inherited
            && regular(&first.values.before)
            && regular(&first.values.after)
            && !inputs.before.has_conflict()
            && !inputs.after.has_conflict()
            && git::get_git_repo(inputs.repo.store()).is_ok()
    }

    fn cached_copies(inputs: &Inputs) -> Option<Arc<CopyRecords>> {
        let (root, cache) = inputs.cache.as_ref()?;
        cache.copies(root, &inputs.sources, inputs.to.id())
    }

    fn paired(inputs: Arc<Inputs>) -> Result<Self, BackendError> {
        let mut copies = CopyRecords::default();
        let mut bytes = 0;
        for source in &inputs.sources {
            let records = inputs
                .repo
                .store()
                .get_copy_records(None, source, inputs.to.id())
                .map_err(snapshot_err)?;
            for record in blocking_iter(records) {
                let record = record.map_err(snapshot_err)?;
                bytes += copy_weight(&record);
                copies.add_records([record]);
            }
        }
        Self::with_records(inputs, copies, bytes)
    }

    fn with_records(
        inputs: Arc<Inputs>,
        copies: CopyRecords,
        bytes: usize,
    ) -> Result<Self, BackendError> {
        let entries = Self::index(&inputs, &copies)?;
        if let Some((root, cache)) = &inputs.cache {
            if !inputs.sources.is_empty() {
                cache.save_copies(
                    root,
                    &inputs.sources,
                    inputs.to.id(),
                    Arc::new(copies),
                    bytes,
                );
            }
        }
        Ok(Self {
            inputs,
            entries,
            pairing: Pairing::Ready,
            moves: OnceLock::new(),
        })
    }

    fn index(inputs: &Inputs, copies: &CopyRecords) -> Result<Vec<Entry>, BackendError> {
        let stream = inputs
            .before
            .diff_with_copies(&inputs.after, &EverythingMatcher, copies);
        let mut entries = Vec::new();
        for item in blocking_iter(stream) {
            entries.push(Entry {
                path: item.path,
                values: item.values.map_err(snapshot_err)?,
                inherited: false,
                stat: OnceLock::new(),
            });
        }
        // A merge may inherit an unchanged conflict from its parents.
        if inputs.after.has_conflict() {
            let seen: HashSet<_> = entries.iter().map(|e| e.path.target()).collect();
            let mut extra = Vec::new();
            for (path, value) in blocking_iter(inputs.after.conflicts()) {
                let value = value.map_err(snapshot_err)?;
                if seen.contains(path.as_ref()) || !file_only_conflict(&value) {
                    continue;
                }
                extra.push(Entry {
                    path: CopiesTreeDiffEntryPath {
                        source: None,
                        target: path,
                    },
                    values: MergeDiff::new(value.clone(), value),
                    inherited: true,
                    stat: OnceLock::new(),
                });
            }
            if !extra.is_empty() {
                entries.extend(extra);
                entries.sort_by(|a, b| a.path.target().cmp(b.path.target()));
            }
        }
        Ok(entries)
    }

    pub fn detail(&self) -> ChangeDetail {
        ChangeDetail {
            id: self.inputs.id.clone(),
            files: self.entries.iter().map(Entry::metadata).collect(),
            truncated: false,
        }
    }

    pub fn file_count(&self) -> usize {
        self.entries.len()
    }

    pub fn path(&self, index: usize) -> Option<&str> {
        self.entries
            .get(index)
            .map(|e| e.path.target().as_internal_file_string())
    }

    /// The complete count for a previously loaded or counted file, without I/O.
    pub fn known_stat(&self, index: usize) -> Option<DiffStat> {
        self.entries.get(index)?.stat.get().copied()
    }

    /// Read a single entry with an independent budget, by its index in this
    /// exact session. No lookup by revset or working-copy path is needed.
    pub fn file(&self, index: usize, expanded: bool) -> Result<FileDiff, BackendError> {
        let entry = self.entries.get(index).ok_or_else(|| {
            BackendError::SnapshotFailed("File is outside this comparison".to_owned())
        })?;
        let meta = entry.metadata();
        Ok(FileDiff {
            path: meta.path,
            renamed_from: meta.renamed_from,
            status: meta.status,
            has_conflict: meta.has_conflict,
            content: self.content(entry, &mut DiffBudget::new(expanded), &Blobs::default())?,
        })
    }

    pub fn commit_id(&self) -> String {
        self.inputs.to.id().hex()
    }

    pub fn change_id(&self) -> String {
        self.inputs.to.change_id().reverse_hex()
    }

    pub fn preview_end(&self) -> usize {
        match self.pairing {
            Pairing::Ready => crate::reader::initial_end(self.file_count(), false),
            Pairing::StableFirstFile => 1,
            Pairing::HeadersOnly => 0,
        }
    }

    /// Until pairing finishes the paths are navigable but read-only.
    pub fn renames_pending(&self) -> bool {
        !matches!(self.pairing, Pairing::Ready)
    }

    pub fn resolve_renames(self: &Arc<Self>) -> Result<Arc<Self>, BackendError> {
        Ok(self
            .resolve_with_cancel(&AtomicBool::new(false))?
            .expect("an uncancellable read always returns a reader"))
    }

    pub fn resolve_with_cancel(
        self: &Arc<Self>,
        cancel: &AtomicBool,
    ) -> Result<Option<Arc<Self>>, BackendError> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if !self.renames_pending() {
            return Ok(Some(self.clone()));
        }
        let resolved = if let Some(copies) = Self::cached_copies(&self.inputs) {
            Self {
                inputs: self.inputs.clone(),
                entries: Self::index(&self.inputs, &copies)?,
                pairing: Pairing::Ready,
                moves: OnceLock::new(),
            }
        } else if let Some(records) = renames::isolated(&self.inputs, &self.entries, cancel) {
            let bytes = records.iter().map(copy_weight).sum();
            let mut copies = CopyRecords::default();
            copies.add_records(records);
            Self::with_records(self.inputs.clone(), copies, bytes)?
        } else {
            // A cancelled preload must never start the expensive fallback.
            // Once entered, jj's copy detector is a single backend operation.
            if cancel.load(Ordering::Relaxed) {
                return Ok(None);
            }
            Self::paired(self.inputs.clone())?
        };
        Ok((!cancel.load(Ordering::Relaxed)).then(|| Arc::new(resolved)))
    }

    fn options(&self) -> ConflictMaterializeOptions {
        ConflictMaterializeOptions {
            marker_style: ConflictMarkerStyle::Diff,
            marker_len: None,
            merge: self.inputs.repo.store().merge_options().clone(),
        }
    }

    fn materialize(&self, entry: &Entry) -> Result<MergeDiff<MaterializedTreeValue>, BackendError> {
        let store = self.inputs.repo.store();
        let old = materialize_tree_value(
            store,
            entry.path.source(),
            entry.values.before.clone(),
            self.inputs.before.labels(),
        );
        let new = materialize_tree_value(
            store,
            entry.path.target(),
            entry.values.after.clone(),
            self.inputs.after.labels(),
        );
        let (before, after) = async { futures::try_join!(old, new) }
            .block_on()
            .map_err(snapshot_err)?;
        Ok(MergeDiff::new(before, after))
    }

    fn file_key(&self, entry: &Entry) -> Option<(&FileCache, Key)> {
        let (repo, cache) = self.inputs.cache.as_ref()?;
        let source = entry
            .path
            .source
            .as_ref()
            .map(|(p, _)| p.as_internal_file_string());
        let key = Key::new(
            repo,
            entry.path.target().as_internal_file_string(),
            source,
            &entry.values,
            self.inputs.mode,
        )?;
        Some((cache, key))
    }

    fn content(
        &self,
        entry: &Entry,
        budget: &mut DiffBudget,
        blobs: &Blobs,
    ) -> Result<FileDiffContent, BackendError> {
        let path = entry.path.target();
        let options = self.options();
        if entry.inherited {
            let _ = entry.stat.set(DiffStat::Unavailable);
            let file = try_materialize_file_conflict_value(
                self.inputs.repo.store(),
                path,
                &entry.values.after,
                self.inputs.after.labels(),
            )
            .block_on()
            .map_err(snapshot_err)?
            .ok_or_else(|| {
                BackendError::SnapshotFailed(format!(
                    "Could not load conflict in {}",
                    path.as_internal_file_string()
                ))
            })?;
            return Ok(conflict_diff_content(&file, &options, budget)
                .unwrap_or_else(|| unrenderable_conflict_content(&file)));
        }
        let source = entry
            .path
            .source
            .as_ref()
            .map(|(p, _)| p.as_internal_file_string());
        let cache = (budget.file_limit == MAX_DIFF_FILE_BYTES)
            .then(|| self.file_key(entry))
            .flatten();
        if let Some(content) = cache
            .as_ref()
            .and_then(|(cache, key)| cache.get(key, budget))
        {
            if let Some(stat) = DiffStat::from_content(&content) {
                let _ = entry.stat.set(stat);
            }
            return Ok(content);
        }
        let (lines, context) = (budget.lines, budget.context);
        budget.skipped_context = false;
        let content = match blobs.pair(&self.inputs, entry, ReadFor::Page)? {
            Pair::General => file_diff_content(
                path,
                source,
                self.materialize(entry)?,
                &options,
                self.inputs.mode,
                budget,
            )?,
            Pair::TooLarge([old_size, new_size]) => {
                let _ = entry.stat.set(DiffStat::Unavailable);
                FileDiffContent::TooLarge { old_size, new_size }
            }
            Pair::Files(left, right, _) => {
                let summary = (budget.file_limit > MAX_DIFF_FILE_BYTES)
                    .then(|| self.file_key(entry))
                    .flatten()
                    .and_then(|(cache, key)| cache.summary(&key));
                diff_parts(
                    path,
                    source,
                    left,
                    right,
                    self.inputs.mode,
                    budget,
                    summary.as_ref().and_then(|s| s.ranges.as_deref()),
                )?
            }
        };
        if let Some(stat) = DiffStat::from_content(&content) {
            let _ = entry.stat.set(stat);
        }
        if context > 0 && !budget.skipped_context {
            if let Some((cache, key)) = cache {
                cache.remember(
                    key,
                    &content,
                    lines - budget.lines,
                    context - budget.context,
                );
            }
        }
        Ok(content)
    }

    pub(in crate::jj) fn full(&self) -> Result<ChangeDiff, BackendError> {
        self.read_range(
            0..self.file_count(),
            DiffBudget::new(false),
            &AtomicBool::new(false),
        )
        .map(|diff| diff.expect("a synchronous read cannot be cancelled"))
    }

    /// Always return all paths in canonical order. Only entries in the requested
    /// range consume the content budget. A cancelled read publishes nothing.
    pub fn page(
        &self,
        range: Range<usize>,
        expanded: bool,
        cancelled: &AtomicBool,
    ) -> Result<Option<ChangeDiff>, BackendError> {
        let mut budget = DiffBudget::new(expanded);
        budget.defer_images = true;
        self.read_range(range, budget, cancelled)
    }

    fn read_range(
        &self,
        range: Range<usize>,
        mut budget: DiffBudget,
        cancelled: &AtomicBool,
    ) -> Result<Option<ChangeDiff>, BackendError> {
        let blobs = Blobs::default();
        let mut full = false;
        let mut files = Vec::with_capacity(self.file_count());
        for (i, entry) in self.entries.iter().enumerate() {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let meta = entry.metadata();
            let content = if full || budget.lines == 0 || !range.contains(&i) {
                FileDiffContent::Omitted
            } else {
                let content = self.content(entry, &mut budget, &blobs)?;
                // Reaching a boundary ends this window. Opening more
                // blobs past it could cost hundreds of MiB in a gallery.
                full = matches!(content, FileDiffContent::Omitted);
                content
            };
            files.push(FileDiff {
                path: meta.path,
                renamed_from: meta.renamed_from,
                status: meta.status,
                has_conflict: meta.has_conflict,
                content,
            });
        }
        Ok(Some(ChangeDiff {
            id: self.inputs.id.clone(),
            from: self.inputs.from.clone(),
            files,
            truncated: false,
        }))
    }

    /// Reuse statistics from rendered files. Count untouched paths without
    /// intraline refinement, layout, hidden context or syntax highlighting.
    pub fn stats(&self, cancelled: &AtomicBool) -> Result<Option<Vec<DiffStat>>, BackendError> {
        self.scan(None, cancelled)
    }

    pub fn moves(&self) -> Option<&Arc<MovedBlocks>> {
        self.moves.get()
    }

    /// Count the remaining edits and identify moved blocks in one pass.
    /// Reuse rendered hunks on the current page. Unloaded files contribute
    /// raw runs from the same line diff that produces the totals.
    pub fn index_moves(
        &self,
        visible: &ChangeDiff,
        cancelled: &AtomicBool,
    ) -> Result<(), BackendError> {
        if self.moves.get().is_none() && !self.renames_pending() {
            self.scan(Some(visible), cancelled)?;
        }
        Ok(())
    }
}

impl DiffStat {
    pub fn from_content(content: &FileDiffContent) -> Option<Self> {
        match content {
            FileDiffContent::Text {
                hunks,
                truncated: false,
                ..
            } => {
                let mut added = 0;
                let mut removed = 0;
                for line in hunks.iter().flat_map(|h| &h.lines) {
                    match line.kind {
                        DiffLineKind::Added => added += 1,
                        DiffLineKind::Removed => removed += 1,
                        DiffLineKind::Context => {}
                    }
                }
                Some(Self::Text { added, removed })
            }
            FileDiffContent::Binary { .. } | FileDiffContent::Image { .. } => Some(Self::Binary),
            FileDiffContent::Conflict { .. } => Some(Self::Unavailable),
            _ => None,
        }
    }
}

impl DiffBudget {
    pub(super) fn new(expanded: bool) -> Self {
        Self {
            lines: if expanded {
                EXPANDED_LINES
            } else {
                MAX_DIFF_TOTAL_LINES
            },
            file_limit: if expanded {
                EXPANDED_BYTES
            } else {
                MAX_DIFF_FILE_BYTES
            },
            images: MAX_IMAGE_TOTAL_BYTES,
            defer_images: false,
            context: 4 << 20,
            skipped_context: false,
        }
    }
}
