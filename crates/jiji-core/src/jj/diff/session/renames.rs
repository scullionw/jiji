//! Sparse rename matrices. jj-lib 0.48's Git backend uses gix with a 50%
//! similarity threshold and a 1000² pair limit. Its inexact score is the
//! number of retained source bytes divided by the longer file's size.
//! Every retained byte belongs to a whole, identical line. Count every
//! destination line whose hash occurs *anywhere* in the source. This is
//! an upper bound, even with repetitions, reordering or hash collisions.
//!
//! Split the candidate graph into independent components. gix still
//! chooses the matches, including all tie breaks, within each component.
//! All potentially matching sources of a destination are in its component,
//! so no decision in a different component can consume one of them.
//! Fall back to the backend whenever these assumptions don't hold.

use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher;
use std::sync::atomic::AtomicUsize;

use foldhash::HashMapExt as _;
use gix::diff::blob::{self, ResourceKind};
use gix::diff::rewrites::{tracker::Change as _, Tracker};
use gix::diff::tree::visit::Change;
use gix::objs::tree::EntryKind;
use jj_lib::backend::{CopyRecord, FileId};
use rayon::prelude::*;
use smallvec::SmallVec;

use super::*;

const LIMIT: usize = 1000;
const MAX_BYTES: usize = 16 << 20;
const MAX_LINES: usize = 250_000;
const MAX_HITS: usize = 4_000_000;

struct Candidate<'a> {
    path: &'a RepoPath,
    change: Change,
    added: bool,
}

impl Candidate<'_> {
    fn path_bytes(&self) -> &gix::bstr::BStr {
        self.path.as_internal_file_string().as_bytes().into()
    }
}

/// Use the Git backend's to-Git blob rules, with no external drivers,
/// attribute sources or user-supplied filters. Reuse its resources when
/// scoring candidates so the index doesn't cause a second blob read.
fn platform(git: &gix::Repository) -> Option<blob::Platform> {
    let attributes = gix::worktree::Stack::new(
        Path::new(""),
        gix::worktree::stack::State::AttributesStack(Default::default()),
        gix::worktree::glob::pattern::Case::Sensitive,
        Vec::new(),
        Vec::new(),
    );
    let filters = gix::filter::plumbing::Pipeline::new(
        git.command_context().ok()?,
        git.object_hash(),
        Default::default(),
    );
    let limits = blob::pipeline::Options {
        large_file_threshold_bytes: MAX_DIFF_FILE_BYTES as u64,
        ..Default::default()
    };
    let pipeline = blob::Pipeline::new(Default::default(), filters, Vec::new(), limits);
    Some(blob::Platform::new(
        Default::default(),
        pipeline,
        blob::pipeline::Mode::ToGit,
        attributes,
    ))
}

fn candidates(entries: &[Entry]) -> Option<Vec<Candidate<'_>>> {
    let mut files = Vec::with_capacity(entries.len());
    let mut dirs = [HashSet::new(), HashSet::new()];
    let mut counts = [0usize; 2];
    let mut seen = HashSet::new();
    for entry in entries {
        let (added, value) = match (
            entry.values.before.as_resolved()?,
            entry.values.after.as_resolved()?,
        ) {
            (None, Some(file)) => (true, file),
            (Some(file), None) => (false, file),
            _ => return None, // modifications may be copy sources
        };
        let TreeValue::File { id, executable, .. } = value else {
            return None;
        };
        let oid = gix::ObjectId::try_from(id.as_bytes()).ok()?;
        if !seen.insert(oid) {
            // Leave identity matching and directory moves to the backend.
            return None;
        }
        let path = entry.path.target();
        let text = path.as_internal_file_string();
        let side = added as usize;
        counts[side] += 1;
        for (end, _) in text.match_indices('/') {
            dirs[side].insert(&text[..end]);
        }
        let entry_mode = if *executable {
            EntryKind::BlobExecutable
        } else {
            EntryKind::Blob
        }
        .into();
        let change = if added {
            Change::Addition {
                entry_mode,
                oid,
                relation: None,
            }
        } else {
            Change::Deletion {
                entry_mode,
                oid,
                relation: None,
            }
        };
        files.push(Candidate {
            path,
            change,
            added,
        });
    }
    // gix includes directories in its limit. Counting every ancestor
    // overestimates that number, which is safe for deciding to fall back.
    let [old, new] = counts;
    if old == 0
        || new == 0
        || (old + dirs[0].len()).saturating_mul(new + dirs[1].len()) > LIMIT * LIMIT
    {
        return None;
    }
    Some(files)
}

fn root(groups: &mut [usize], mut i: usize) -> usize {
    while groups[i] != i {
        groups[i] = groups[groups[i]];
        i = groups[i];
    }
    i
}

/// Reserve space before inflating. The loose reader enforces the maximum
/// itself, so we can return the unused part of the reservation afterwards.
fn read_candidate(
    id: gix::ObjectId,
    git: &gix::Repository,
    loose: Option<&blobs::Loose>,
    remaining: &AtomicUsize,
) -> Option<Vec<u8>> {
    let reserve = |amount| {
        remaining
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |left| {
                left.checked_sub(amount)
            })
            .is_ok()
    };
    if let Some(loose) = loose.filter(|_| reserve(MAX_DIFF_FILE_BYTES)) {
        if let Some(data) = loose.read(id) {
            remaining.fetch_add(
                MAX_DIFF_FILE_BYTES.checked_sub(data.len())?,
                Ordering::Relaxed,
            );
            return Some(data);
        }
        remaining.fetch_add(MAX_DIFF_FILE_BYTES, Ordering::Relaxed);
    }
    let size = usize::try_from(git.find_header(id).ok()?.size()).ok()?;
    if !(1..=MAX_DIFF_FILE_BYTES).contains(&size) || !reserve(size) {
        return None;
    }
    let data = git.find_blob(id).ok()?.take_data();
    (data.len() == size).then_some(data)
}

/// Overlap blob reads using the same small pool as change statistics.
/// Only the local Git handle sees these objects. The platform still does
/// binary classification and all similarity scoring.
fn preload(
    inputs: &Inputs,
    git: &gix::Repository,
    files: &[Candidate],
    pool: &rayon::ThreadPool,
    cancel: &AtomicBool,
) -> Option<gix::odb::memory::Storage> {
    let remaining = AtomicUsize::new(MAX_BYTES);
    let sides = [false, true].map(|side| {
        let sample = files.iter().find(|f| f.added == side)?;
        let header = git.find_header(sample.change.id()).ok()?;
        blobs::Loose::for_header(git, &header)
    });
    let store = inputs.repo.store();
    let objects: Vec<_> = pool.install(|| {
        files
            .par_iter()
            .with_min_len(12)
            .map_init(
                || git::get_git_repo(store).ok(),
                |git, file| {
                    if cancel.load(Ordering::Relaxed) {
                        return None;
                    }
                    let id = file.change.id().to_owned();
                    let data = read_candidate(
                        id,
                        git.as_ref()?,
                        sides[file.added as usize].as_ref(),
                        &remaining,
                    )?;
                    Some((id, (gix::objs::Kind::Blob, data)))
                },
            )
            .collect::<Option<Vec<_>>>()
    })?;
    let mut storage = gix::odb::memory::Storage::default();
    storage.extend(objects);
    Some(storage)
}

fn partition(
    files: &[Candidate],
    git: &gix::Repository,
    cache: &mut blob::Platform,
    cancel: &AtomicBool,
) -> Option<Vec<Vec<usize>>> {
    // Most lines belong to only one source file. Keep its index inline
    // and reserve a modest number of lines per file to avoid rehashes.
    // A collision can only add work for the exact matcher. No review
    // fingerprint or final rename decision depends on this digest.
    let capacity = (files.len() * 32).min(32_768);
    let mut sources = foldhash::HashMap::<u64, SmallVec<[usize; 1]>>::with_capacity(capacity);
    let mut groups = (0..files.len()).collect::<Vec<_>>();
    let mut scores = vec![0usize; files.len()];
    let mut hits = 0;
    let mut lines = 0;
    let mut bytes = 0;
    let mut sizes = vec![0; files.len()];
    for added in [false, true] {
        let side = if added {
            ResourceKind::NewOrDestination
        } else {
            ResourceKind::OldOrSource
        };
        for (i, file) in files.iter().enumerate().filter(|(_, f)| f.added == added) {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            cache
                .set_resource(
                    file.change.id().to_owned(),
                    file.change.entry_mode().kind(),
                    file.path_bytes(),
                    side,
                    &git.objects,
                )
                .ok()?;
            let resource = cache.resource(side)?;
            // A binary or oversized resource has no slice and falls
            // through to jj. The platform already checked its Git header.
            let size = resource.data.as_slice()?.len();
            bytes += size;
            sizes[i] = size;
            if size == 0 || bytes > MAX_BYTES {
                return None;
            }
            for line in resource.intern_source() {
                lines += 1;
                if lines > MAX_LINES {
                    return None;
                }
                let key = sources.hasher().hash_one(line);
                if !added {
                    let from = sources.entry(key).or_default();
                    if from.last() != Some(&i) {
                        from.push(i);
                    }
                } else if let Some(from) = sources.get(&key) {
                    hits += from.len();
                    if hits > MAX_HITS {
                        return None;
                    }
                    for &j in from {
                        scores[j] += line.len();
                    }
                }
            }
            if added {
                for (j, score) in scores.iter_mut().enumerate() {
                    if std::mem::take(score) * 2 >= size.max(sizes[j]) {
                        let a = root(&mut groups, i);
                        let b = root(&mut groups, j);
                        groups[b] = a;
                    }
                }
            }
        }
    }
    let mut components = vec![Vec::new(); files.len()];
    for i in 0..files.len() {
        components[root(&mut groups, i)].push(i);
    }
    Some(components)
}

pub(super) fn isolated(
    inputs: &Inputs,
    entries: &[Entry],
    cancel: &AtomicBool,
) -> Option<Vec<CopyRecord>> {
    let [base] = inputs.sources.as_slice() else {
        return None;
    };
    if entries.len() > 2 * LIMIT || inputs.before.has_conflict() || inputs.after.has_conflict() {
        return None;
    }
    let mut git = git::get_git_repo(inputs.repo.store()).ok()?;
    let files = candidates(entries)?;
    if files.len() >= 64 {
        if let Some(pool) = super::scan::workers() {
            git.objects
                .set_object_memory(preload(inputs, &git, &files, pool, cancel)?);
        }
    }
    let mut cache = platform(&git)?;
    let components = partition(&files, &git, &mut cache, cancel)?;
    // The platform now holds the resources it needs.
    git.objects.take_object_memory();
    let mut records = Vec::new();
    let paths: HashMap<_, _> = files
        .iter()
        .map(|f| (f.change.id().to_owned(), f.path))
        .collect();
    for group in components.into_iter().filter(|group| group.len() > 1) {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        let mut tracker = Tracker::new(gix::diff::Rewrites {
            copies: None,
            percentage: Some(0.5),
            limit: LIMIT,
            track_empty: false,
        });
        for i in group {
            let f = &files[i];
            if tracker
                .try_push_change(f.change.clone(), f.path_bytes())
                .is_some()
            {
                return None;
            }
        }
        // emit can return success after an early Break. Never publish the
        // prefix it emitted, even if the caller resets the flag.
        let mut interrupted = false;
        tracker
            .emit(
                |target, source| {
                    if cancel.load(Ordering::Relaxed) {
                        interrupted = true;
                        return std::ops::ControlFlow::Break(());
                    }
                    if let Some(source) = source {
                        records.push(CopyRecord {
                            source: paths[&source.id].to_owned(),
                            target: paths[target.change.id()].to_owned(),
                            source_commit: base.clone(),
                            target_commit: inputs.to.id().clone(),
                            source_file: FileId::from_bytes(source.id.as_slice()),
                        });
                    }
                    std::ops::ControlFlow::Continue(())
                },
                &mut cache,
                &git.objects,
                |_| Ok::<_, std::convert::Infallible>(()),
            )
            .ok()?;
        if interrupted {
            return None;
        }
    }
    (!cancel.load(Ordering::Relaxed)).then_some(records)
}

#[cfg(test)]
impl DiffSession {
    pub(in crate::jj) fn full_pairing_for_test(&self, expect_sparse: bool) -> ChangeDetail {
        assert_eq!(
            isolated(&self.inputs, &self.entries, &AtomicBool::new(false)).is_some(),
            expect_sparse
        );
        // Bypass the pair cache and sparse partitioning entirely.
        Self::paired(self.inputs.clone()).unwrap().detail()
    }
}
