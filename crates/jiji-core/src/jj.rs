//! jj-lib-backed implementation of `RepoBackend`.
//!
//! Every `open` loads the workspace fresh, reads the repo at the current
//! operation head, and denormalizes it into the UI snapshot DTOs. All jj-lib
//! types stay inside this module; hosts consume snapshot and local workflow
//! DTOs.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

use base64::Engine as _;
use futures::StreamExt as _;
use jj_lib::backend::{CommitId, CopyId, MergedTreeValue, MergedTreeValueExt as _, Timestamp, TreeValue};
use jj_lib::commit::Commit;
use jj_lib::dag_walk_async;
use jj_lib::conflicts::{
    choose_materialized_conflict_marker_len, materialize_merge_result_to_bytes,
    materialized_diff_stream, try_materialize_file_conflict_value, update_from_content,
    ConflictMarkerStyle, ConflictMaterializeOptions, MaterializedFileConflictValue,
    MaterializedTreeValue, MIN_CONFLICT_MARKER_LEN,
};
use jj_lib::copies::{CopiesTreeDiffEntry, CopiesTreeDiffEntryPath, CopyOperation, CopyRecords};
use jj_lib::diff::{ContentDiff, DiffHunkKind};
use jj_lib::diff_presentation::unified::{git_diff_part, GitDiffPart};
use jj_lib::diff_presentation::LineCompareMode;
use jj_lib::evolution;
use jj_lib::fileset::{self, FilesetDiagnostics, FilesetParseContext};
use jj_lib::config::ConfigGetError;
use jj_lib::git::{
    self, load_default_fetch_bookmarks, GitFetch, GitFetchRefExpression, GitProgress,
    GitSidebandLineTerminator, GitSubprocessCallback, REMOTE_NAME_FOR_LOCAL_GIT_REPO,
};
use jj_lib::gitignore::{GitIgnoreError, GitIgnoreFile};
use jj_lib::hex_util;
use jj_lib::matchers::{DifferenceMatcher, EverythingMatcher, FilesMatcher, NothingMatcher};
use jj_lib::merge::{Diff as MergeDiff, Merge};
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::object_id::{HexPrefix, ObjectId, PrefixResolution};
use jj_lib::op_store::{OpStoreError, OperationId, RefTarget, RemoteRefState, ViewId};
use jj_lib::op_walk;
use jj_lib::operation::Operation;
use jj_lib::ref_name::{RefName, RemoteName, RemoteRefSymbol, WorkspaceName};
use jj_lib::refs::{classify_ref_push_action, LocalAndRemoteRef, RefPushAction};
use jj_lib::repo::{ReadonlyRepo, Repo};
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use jj_lib::ui_path::RepoPathUiConverter;
use jj_lib::revset::{
    self, ResolvedRevsetExpression, RevsetAliasesMap, RevsetDiagnostics, RevsetExpression,
    RevsetExtensions, RevsetParseContext, RevsetWorkspaceContext, SymbolResolver,
};
use jj_lib::absorb::{absorb_hunks, split_hunks_to_trees, AbsorbSource, SelectedTrees};
use jj_lib::annotate::FileAnnotator;
use jj_lib::rewrite::{
    duplicate_commits_onto_parents, merge_commit_trees, move_commits, rebase_to_dest_parent, restore_tree,
    squash_commits, CommitWithSelection, MoveCommitsLocation, MoveCommitsTarget, RebaseOptions,
    RebasedCommit, RewriteRefsOptions,
};
use jj_lib::settings::{HumanByteSize, UserSettings};
use jj_lib::store::Store;
use jj_lib::str_util::StringExpression;
use jj_lib::transaction::Transaction;
use jj_lib::working_copy::SnapshotOptions;
use jj_lib::view::View;
use jj_lib::default_backend_factories::{default_backend_factories, default_working_copy_factories};
use jj_lib::workspace::{
    DefaultWorkspaceLoaderFactory, WorkingCopyFreshness, Workspace, WorkspaceLoaderFactory as _,
};
use pollster::FutureExt as _;

use crate::name_list;
use crate::backend::{validate_repo_path, BackendError, RepoBackend};
use crate::settings::{fileset_aliases, load_settings, load_user_settings, revset_aliases, UserConfigSource};
use crate::snapshot::*;

mod conflicts;
mod hunks;
mod operations;
mod rebase;
use hunks::line_hunks;
pub mod hidden;
mod taken;

/// Synchronous iteration over a jj-lib stream. Revsets, operation walks and
/// evolog walks are streams since jj-lib 0.40; every backend call already
/// runs on its own blocking thread, so they are drained in place.
fn blocking_iter<S: futures::Stream>(stream: S) -> impl Iterator<Item = S::Item> {
    futures::executor::block_on_stream(Box::pin(stream))
}

trait RevsetBlockingExt<'a> {
    /// The revset's commit ids, children before parents.
    fn iter_blocking(
        &self,
    ) -> impl Iterator<Item = Result<CommitId, jj_lib::revset::RevsetEvaluationError>> + 'a;
}

impl<'a> RevsetBlockingExt<'a> for Box<dyn revset::Revset + 'a> {
    fn iter_blocking(
        &self,
    ) -> impl Iterator<Item = Result<CommitId, jj_lib::revset::RevsetEvaluationError>> + 'a {
        futures::executor::block_on_stream(self.stream())
    }
}

/// Changes grouped into the default graph, plus the working copy if it
/// falls outside this window.
const MAX_MUTABLE_NODES: usize = 500;
/// Commits a view lens (Team, All, a custom revset, …) may add to a
/// snapshot. Past this the snapshot reports itself truncated; the graph is
/// unreadable at this depth anyway and the UI stays scrollable.
const MAX_VIEW_NODES: usize = 1000;
/// Operation log entries included in a snapshot (newest first).
const MAX_OPERATIONS: usize = 50;
/// Effect chips per operation; past this only a count is reported.
const MAX_OP_EFFECTS: usize = 6;
/// `behind_trunk` is informational; stop counting past this.
const MAX_BEHIND_COUNT: usize = 999;
/// Changed-file lists are for inspection, not bulk processing; cap them so a
/// vendored-dependency commit cannot flood the UI.
const MAX_CHANGED_FILES: usize = 1000;
/// `trunk_text_file` reads repo docs (a PR template) destined for PR
/// bodies; anything bigger than this is not a document worth inlining.
const MAX_TRUNK_TEXT_FILE_BYTES: u64 = 100 * 1024;

/// Paths named by a landing check or an absorb destination. Count the rest.
const MAX_PREVIEW_PATHS: usize = 12;
/// Per-side file size limit for content diffs; larger files render as a
/// "too large" placeholder instead of hunks.
const MAX_DIFF_FILE_BYTES: usize = 1 << 20;
/// Total rendered diff lines per change across all files; past this the
/// remaining files keep their list entry but skip content ("omitted").
const MAX_DIFF_TOTAL_LINES: isize = 20_000;
/// Per-side cap for inlining image bytes into a diff response; a larger
/// image still gets an entry with its metadata, just no preview.
pub const MAX_IMAGE_INLINE_BYTES: usize = 8 << 20;
/// Total inlined image bytes per change across all files — the image
/// counterpart of `MAX_DIFF_TOTAL_LINES`, keeping one response (and any
/// cache holding it) bounded when a change carries many images. Later
/// images keep their metadata and drop the preview.
pub const MAX_IMAGE_TOTAL_BYTES: usize = 16 << 20;
/// Unified-diff context lines, matching jj's default.
const DIFF_CONTEXT_LINES: usize = 3;
/// Linking bases through elided history costs ancestry checks quadratic in
/// the base count; past this many bases the spine is unreadable anyway.
const MAX_LINKED_BASES: usize = 64;
/// History search walks at most this many commits before reporting itself
/// truncated — interactive latency beats exhaustiveness, and the caps are
/// visible in the result so the surface can say how far it got.
const MAX_SEARCH_COMMITS: usize = 1000;
/// Matching changes per search; a query this common needs narrowing, not
/// more scrolling.
const MAX_SEARCH_HITS: usize = 100;
/// Matching files reported per hit; past this only a count.
const MAX_SEARCH_FILES: usize = 8;
/// Wall-clock budget per search. Materializing file contents dominates,
/// and a huge repo should degrade to a truncated answer, not a hang.
const SEARCH_TIME_BUDGET: std::time::Duration = std::time::Duration::from_millis(3500);

/// Versions per evolog answer. A chain deeper than this is pathological
/// churn; the walk stops and reports itself truncated. Version-restore
/// verifies membership with the same bound, so everything the panel can
/// show stays restorable.
const MAX_EVOLOG_ENTRIES: usize = 100;

/// Lines per annotate answer; a longer file reports itself truncated. The
/// attribution walk still runs over the whole file (jj-lib computes it in
/// one pass) — only the rendered payload is bounded.
const MAX_ANNOTATE_LINES: usize = 10_000;

const TRUNK_CANDIDATES: [&str; 3] = ["main", "master", "trunk"];

pub struct JjBackend {
    /// Where user-level jj config comes from. The default discovers it like
    /// the jj CLI; tests pin it so they never read the developer's machine.
    user_config: UserConfigSource,
    operations: operations::Cache,
}

impl Default for JjBackend {
    fn default() -> Self {
        Self::with_user_config(UserConfigSource::Discover)
    }
}

impl JjBackend {
    pub fn with_user_config(user_config: UserConfigSource) -> Self {
        Self {
            user_config,
            operations: operations::Cache::default(),
        }
    }

    fn load_workspace(&self, path: &Path) -> Result<Workspace, BackendError> {
        validate_repo_path(path)?;
        let settings = load_settings(path, &self.user_config)?;
        DefaultWorkspaceLoaderFactory
            .create(path)
            .and_then(|loader| {
                let factories = default_backend_factories();
                loader.load(&settings, &factories, &default_working_copy_factories())
            })
            .map_err(|err| BackendError::OpenFailed(err.to_string()))
    }

    /// Loads the repo for reading. Reads never record an operation, so they
    /// take no write lock and stay responsive while a fetch runs.
    fn load_repo_at_head(&self, path: &Path) -> Result<(Workspace, Arc<ReadonlyRepo>), BackendError> {
        let workspace = self.load_workspace(path)?;
        let repo = load_head(&workspace)?;
        Ok((workspace, repo))
    }

    /// Loads the repo for a call that may record operations (every sync,
    /// mutation, fetch and push), holding the repo's write lock from before
    /// the head is read until the guard drops. See `RepoWriteLock`.
    fn load_repo_for_write(
        &self,
        path: &Path,
    ) -> Result<(RepoWriteGuard, Workspace, Arc<ReadonlyRepo>), BackendError> {
        let workspace = self.load_workspace(path)?;
        let guard = RepoWriteLock::acquire(workspace.repo_path());
        let repo = load_head(&workspace)?;
        Ok((guard, workspace, repo))
    }

    /// Shared body of `delete_bookmark` and `delete_bookmark_at`. With
    /// `expected`, the bookmark is deleted only while it points at exactly
    /// that commit; the test runs under the write lock, after the working
    /// copy is snapshotted, so nothing can move it in between.
    fn delete_bookmark_if(
        &self,
        path: &Path,
        name: &str,
        expected: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let name = name.trim();
        let target = repo.view().get_local_bookmark(RefName::new(name)).clone();
        if target.is_absent() {
            return Err(BackendError::BookmarkMissing(name.to_owned()));
        }
        if let Some(expected) = expected {
            // `expected` has to name one commit, and the bookmark has to
            // point at that commit and no other.
            let still_there = match (resolve_commit_id(&repo, expected)?, target.as_normal()) {
                (Some(expected), Some(at)) => expected == *at,
                _ => false,
            };
            if !still_there {
                return Err(BackendError::MutationFailed(format!(
                    "bookmark \u{201c}{name}\u{201d} no longer points at {expected}; it was \
                     left in place"
                )));
            }
        }
        let target_change = target
            .present_adds()
            .next()
            .map(|id| display_id_of(repo.as_ref(), id))
            .transpose()?;
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(name), RefTarget::absent());
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("delete bookmark {name}"),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Deleted {name}"),
            target_change,
        })
    }

    /// Shared body of `abandon_changes` and `abandon_landed`. With
    /// `leaves_only`, nothing is abandoned while a change that is not in
    /// the set sits on it. The look runs under the write lock, after the
    /// working copy is snapshotted, so a change started a moment ago
    /// counts.
    fn abandon_set(
        &self,
        path: &Path,
        change_ids: &[String],
        leaves_only: bool,
        operation_id: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        // Curated deviation: the CLI prints "No revisions to abandon." and
        // exits cleanly; an empty list from a confirmed plan is a stale
        // plan, so it refuses instead.
        if change_ids.is_empty() {
            return Err(BackendError::MutationFailed(
                "there are no changes to abandon".to_owned(),
            ));
        }
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        check_operation(&repo, operation_id, "selection")?;
        let mut commits: Vec<Commit> = Vec::new();
        let mut display_ids: Vec<String> = Vec::new();
        for change_id in change_ids {
            let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
            if leaves_only {
                // A landed commit that someone else's branch still has
                // in its history is immutable to jj and is swept all the
                // same: it landed, and hiding it here rewrites nothing.
                check_not_settled(&workspace, repo.as_ref(), &commit, change_id)?;
            } else {
                check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;
            }
            // Duplicates collapse like the CLI's revset union.
            if !commits.iter().any(|c| c.id() == commit.id()) {
                commits.push(commit);
                display_ids.push(change_id.clone());
            }
        }
        // The CLI resolves its arguments as one revset, which iterates
        // newest-first, and quotes whichever commit comes first in that
        // order in the op description — match it by evaluating the same
        // set (probed empirically: input order does not matter).
        let expr = RevsetExpression::commits(commits.iter().map(|c| c.id().clone()).collect());
        if leaves_only {
            // What sits on the set, among what is visible here. Asked by
            // itself: taken together with `immutable_heads()`, which can
            // name commits hidden here, the hidden would count too.
            let outside: Vec<_> = all_revisions(expr.children().minus(&expr), repo.as_ref())?;
            // Someone else's commits sitting on the landed ones: a pull
            // request that was based on the landed branch and has not
            // been rebased yet. Abandoning under them would rewrite them.
            // The landed commits stay, as part of that branch's history,
            // and that is not a failure of the sweep. Someone else's are
            // the commits of a branch that is no bookmark here and under
            // no bookmark of the user's; anything else that sits there
            // (a change of the user's that such a branch holds, a tagged
            // commit) stops the sweep below and is named.
            let theirs: HashSet<_> = all_revisions(
                RevsetExpression::commits(outside.clone())
                    .intersection(&someone_elses_expression(&workspace, repo.as_ref())?),
                repo.as_ref(),
            )?;
            let theirs_sit = !theirs.is_empty();
            let mut sitting: Vec<String> = Vec::new();
            for commit_id in outside.iter().filter(|id| !theirs.contains(id)) {
                sitting.push(display_id_of(repo.as_ref(), commit_id)?);
            }
            if sitting.is_empty() && theirs_sit {
                let set: Vec<CommitId> = commits.iter().map(|c| c.id().clone()).collect();
                let resting = branches_resting_on(repo.as_ref(), &set)?;
                return Ok(MutationOutcome {
                    operation_id: None,
                    summary: format!(
                        "{}{} in place: {} still {} on {}",
                        crate::backend::LANDED_LEFT_IN_PLACE,
                        display_ids.join(", "),
                        if resting.is_empty() {
                            "a branch that is not a bookmark here".to_owned()
                        } else {
                            name_list(&resting)
                        },
                        if resting.len() > 1 { "build" } else { "builds" },
                        if display_ids.len() == 1 { "it" } else { "them" },
                    ),
                    target_change: None,
                });
            }
            if !sitting.is_empty() {
                return Err(BackendError::MutationFailed(format!(
                    "{} {} on the landed commits and {} not one of them: abandoning them \
                     would move it onto what was below them",
                    sitting.join(", "),
                    if sitting.len() == 1 { "sits" } else { "sit" },
                    if sitting.len() == 1 { "is" } else { "are" },
                )));
            }
        }
        let revset = expr.evaluate(repo.as_ref()).map_err(snapshot_err)?;
        let mut ordered: Vec<Commit> = Vec::new();
        for commit_id in revset.iter_blocking() {
            let commit_id = commit_id.map_err(snapshot_err)?;
            let commit = repo.store().get_commit(&commit_id).map_err(snapshot_err)?;
            ordered.push(commit);
        }
        let newest = ordered.first().expect("the set is non-empty");
        let oldest = ordered.last().expect("the set is non-empty");
        // The selection ends up where the graph collapses to: the first
        // parent of the oldest abandoned change (outside the set by
        // topological order).
        let parent = repo
            .store()
            .get_commit(&oldest.parent_ids()[0])
            .map_err(snapshot_err)?;
        let parent_display = display_id(repo.as_ref(), &parent);

        let description = if ordered.len() == 1 {
            format!("abandon commit {}", newest.id().hex())
        } else {
            format!(
                "abandon commit {} and {} more",
                newest.id().hex(),
                ordered.len() - 1
            )
        };
        let mut tx = repo.start_transaction();
        for commit in &ordered {
            tx.repo_mut().record_abandoned_commit(commit);
        }
        // Same semantics as the single abandon: bookmarks on abandoned
        // changes are deleted, an abandoned working copy respawns inside
        // the rebase, and chains inside the set reparent transitively.
        let options = RebaseOptions {
            rewrite_refs: RewriteRefsOptions {
                delete_abandoned_bookmarks: true,
            },
            ..Default::default()
        };
        pollster::block_on(tx.repo_mut().rebase_descendants_with_options(&RevsetExpression::none(), &options, |_, _| {}))
            .map_err(mutation_err)?;
        let new_repo = finish_mutation(&mut workspace, &repo, tx, description)?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Abandoned {}", display_ids.join(", ")),
            target_change: Some(parent_display),
        })
    }
}

fn load_head(workspace: &Workspace) -> Result<Arc<ReadonlyRepo>, BackendError> {
    pollster::block_on(workspace.load_at_head())
        .map_err(|err| BackendError::OpenFailed(err.to_string()))
}

/// One jj writer per repo at a time within this process. jj itself is
/// lock-free: two transactions started from the same operation both commit,
/// and the next load merges the divergent operations. That merge is not
/// always benign. A watcher refresh that imports git refs while a fetch is
/// still rewriting them sees a torn state (`--prune` has deleted a merged
/// PR's branch, trunk has not moved yet), abandons the PR's commits, and
/// the merge with the fetch's operation then rebases every trunk commit
/// built on them — local trunk diverges from its remote. Jiji runs its own
/// work concurrently (the upstream fetch on open, the watcher, auto-land,
/// user actions), so it serializes that work instead: the waiting writer
/// loads the head only once the previous one committed.
///
/// Keyed by the canonical `.jj/repo` directory, which every workspace of a
/// repo shares along with its operation log. Process-wide, so every
/// `JjBackend` instance agrees. Another process (the jj CLI) is not covered;
/// that is jj's own concurrency model.
struct RepoWriteLock;

type RepoWriteGuard = std::sync::MutexGuard<'static, ()>;

impl RepoWriteLock {
    fn acquire(repo_path: &Path) -> RepoWriteGuard {
        static LOCKS: std::sync::OnceLock<
            std::sync::Mutex<HashMap<std::path::PathBuf, &'static std::sync::Mutex<()>>>,
        > = std::sync::OnceLock::new();
        let key = repo_path
            .canonicalize()
            .unwrap_or_else(|_| repo_path.to_owned());
        let lock: &'static std::sync::Mutex<()> = {
            let mut locks = LOCKS
                .get_or_init(Default::default)
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            // One small mutex per repo ever opened, alive for the process.
            locks
                .entry(key)
                .or_insert_with(|| Box::leak(Box::new(std::sync::Mutex::new(()))))
        };
        // The lock guards no data, so a writer that panicked leaves nothing
        // inconsistent behind; jj's own transaction was never committed.
        lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl JjBackend {
    /// What `git_fetch` does, and with `also` the branch of that name
    /// from each remote that is fetched, whatever that remote is set to
    /// bring (`remotes.<name>.fetch-bookmarks`, its refspecs).
    fn fetch_from(
        &self,
        path: &Path,
        remotes: Option<&[String]>,
        also: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let settings = workspace.settings().clone();

        let all_remotes = git::get_all_remote_names(repo.store()).map_err(|err| {
            BackendError::MutationFailed(format!("could not list git remotes: {err}"))
        })?;

        // Which remotes to fetch, kept in remote-listing order — the CLI's
        // op description follows `get_all_remote_names`, not the order the
        // names were asked for in (pinned empirically: `git.fetch =
        // ["upstream", "mirror"]` records `…remote(s) mirror, upstream`).
        let matching: Vec<&RemoteName> = match remotes {
            Some(names) => {
                let mut wanted: Vec<&str> = Vec::new();
                for raw in names {
                    let name = raw.trim();
                    if name.is_empty() || wanted.contains(&name) {
                        continue;
                    }
                    // Curated deviation: an explicitly-named remote that
                    // does not exist refuses (the CLI warns "No matching
                    // remotes" and continues) — from an explicit action
                    // that is a stale plan.
                    if !all_remotes.iter().any(|r| r.as_str() == name) {
                        return Err(BackendError::MutationFailed(format!(
                            "there is no git remote named \u{201c}{name}\u{201d}"
                        )));
                    }
                    wanted.push(name);
                }
                all_remotes
                    .iter()
                    .map(AsRef::as_ref)
                    .filter(|r: &&RemoteName| wanted.contains(&r.as_str()))
                    .collect()
            }
            None => {
                let expr = default_remotes(&settings, "git.fetch", &all_remotes)?;
                let matcher = expr.to_matcher();
                // CLI parity: a configured name with no matching remote
                // only warns — a `git.fetch` entry pointing at a removed
                // remote must not break the background cadence.
                for name in expr.exact_strings() {
                    if all_remotes.iter().all(|r| r.as_str() != name) {
                        tracing::warn!(remote = name, "git.fetch names a remote that does not exist");
                    }
                }
                all_remotes
                    .iter()
                    .map(AsRef::as_ref)
                    .filter(|r: &&RemoteName| matcher.is_match(r.as_str()))
                    .collect()
            }
        };
        if matching.is_empty() {
            return Err(BackendError::MutationFailed(
                "there are no git remotes to fetch from".to_owned(),
            ));
        }

        // Per-remote branch/tag selection, like the CLI: the
        // `remotes.<name>.fetch-bookmarks`/`fetch-tags` settings when set,
        // else the remote's own fetch refspecs from git config. With no
        // explicit tag selection git's implicit tag-following stays on.
        let git_repo = git::get_git_backend(repo.store())
            .map_err(mutation_err)?
            .git_repo();
        let mut ref_exprs = Vec::with_capacity(matching.len());
        for remote in &matching {
            let bookmark = match remote_fetch_expression(&settings, remote, "fetch-bookmarks")? {
                Some(expr) => expr,
                None => {
                    let (ignored, expr) =
                        load_default_fetch_bookmarks(remote, &git_repo).map_err(|err| {
                            BackendError::MutationFailed(format!(
                                "could not read fetch refspecs for {}: {err}",
                                remote.as_str()
                            ))
                        })?;
                    for spec in ignored.0 {
                        tracing::warn!(
                            refspec = %spec.refspec,
                            reason = spec.reason,
                            "ignored a fetch refspec"
                        );
                    }
                    expr
                }
            };
            // A branch the caller is about to act on comes with the rest,
            // whatever this remote is set to bring.
            let bookmark = match also {
                Some(name) if !bookmark.to_matcher().is_match(name) => {
                    bookmark.union(StringExpression::exact(name))
                }
                _ => bookmark,
            };
            // Tags fetch like bookmarks since jj 0.44 (as `<name>@<remote>`,
            // tracked by local tags); `remotes.<name>.fetch-tags` narrows
            // them, exactly like the CLI.
            let tag = remote_fetch_expression(&settings, remote, "fetch-tags")?
                .unwrap_or_else(StringExpression::all);
            ref_exprs.push((*remote, GitFetchRefExpression { bookmark, tag }));
        }

        let op_description = format!(
            "fetch from git remote(s) {}",
            matching
                .iter()
                .map(|n| n.as_symbol().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        );
        let remotes_label = match &matching[..] {
            [one] => one.as_str().to_owned(),
            [a, b] => format!("{} and {}", a.as_str(), b.as_str()),
            many => format!("{} remotes", many.len()),
        };

        let subprocess_options = git::GitSubprocessOptions::from_settings(&settings)
            .map_err(|err| BackendError::ConfigInvalid(format!("git.executable-path: {err}")))?;
        let import_options = git_import_options(&settings)?;
        let mut tx = repo.start_transaction();
        let stats = {
            let mut fetch = GitFetch::new(tx.repo_mut(), subprocess_options, &import_options)
                .map_err(mutation_err)?;
            for (remote, ref_expr) in &ref_exprs {
                fetch
                    .fetch(remote, ref_expr, &mut QuietGitCallback, None)
                    .map_err(|err| {
                        BackendError::MutationFailed(format!(
                            "could not fetch from {}: {err}",
                            remote.as_str()
                        ))
                    })?;
            }
            pollster::block_on(fetch.import_refs()).map_err(mutation_err)?
        };
        if !stats.failed_ref_names.is_empty() {
            tracing::warn!(
                count = stats.failed_ref_names.len(),
                "some fetched git refs failed to import"
            );
        }
        if !tx.repo().has_changes() {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("Nothing new on {remotes_label}"),
                target_change: None,
            });
        }
        let moved = stats.changed_remote_bookmarks.len();
        let new_repo = finish_mutation(&mut workspace, &repo, tx, op_description)?;
        // Nor is one this fetch found deleted.
        taken::forget_gone(&workspace, new_repo.view());
        let summary = match moved {
            0 => format!("Fetched from {remotes_label}"),
            1 => format!("Fetched 1 bookmark update from {remotes_label}"),
            n => format!("Fetched {n} bookmark updates from {remotes_label}"),
        };
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: None,
        })
    }
}

impl RepoBackend for JjBackend {
    fn hidden(&self, path: &Path) -> Result<Vec<hidden::HiddenEntry>, BackendError> {
        self.hidden(path)
    }

    fn archive_at_operation(
        &self,
        path: &Path,
        action: &crate::backend::ArchiveAction,
        operation: &str,
        dry_run: bool,
    ) -> Result<hidden::HiddenEntry, BackendError> {
        use crate::backend::ArchiveAction::*;
        match action {
            Hide { change, stack } => self.hide_at(path, change, *stack, dry_run, Some(operation)),
            Unhide(id) => self.unhide_at(path, id, dry_run, Some(operation)),
        }
    }

    fn open(&self, path: &Path) -> Result<RepoSnapshot, BackendError> {
        self.open_with(path, &SnapshotView::default())
    }

    fn open_with(&self, path: &Path, view: &SnapshotView) -> Result<RepoSnapshot, BackendError> {
        let (workspace, repo) = self.load_repo_at_head(path)?;
        build_snapshot(&workspace, &repo, view, &self.operations)
    }

    fn refresh(&self, path: &Path) -> Result<RepoSnapshot, BackendError> {
        self.refresh_with(path, &SnapshotView::default())
    }

    fn init_colocated(&self, root: &Path) -> Result<(), BackendError> {
        let display = root.display().to_string();
        if !root.is_dir() {
            return Err(BackendError::NotADirectory(display));
        }
        if root.join(".jj").exists() {
            return Err(BackendError::MutationFailed(format!(
                "{display} already has a .jj folder"
            )));
        }
        let git_dir = root.join(".git");
        if !git_dir.is_dir() {
            return Err(BackendError::MutationFailed(format!(
                "{display} is not the root of a Git repository (linked worktrees and \
                 submodules cannot be colocated)"
            )));
        }
        // The CLI's `jj git init --colocate` in an existing Git repo: an
        // external-git workspace whose Git repo is the colocated `.git`.
        let settings = load_user_settings(&self.user_config)?;
        let (workspace, repo) = pollster::block_on(Workspace::init_external_git(
            &settings,
            root,
            WorkspaceName::DEFAULT,
            &git_dir,
        ))
        .map_err(|err| BackendError::OpenFailed(err.to_string()))?;
        // Git must not see jj's own files.
        std::fs::write(root.join(".jj").join(".gitignore"), "/*\n").map_err(|err| {
            BackendError::MutationFailed(format!("could not write .jj/.gitignore: {err}"))
        })?;
        // Import every branch and tag first, so all reachable commits are
        // indexed in chronological order — without abandoning anything or
        // recording synthetic predecessors for a whole history, like the CLI.
        let options = git::GitImportOptions {
            abandon_unreachable_commits: false,
            record_synthetic_predecessors: false,
            ..git_import_options(workspace.settings())?
        };
        let mut tx = repo.start_transaction();
        tx.set_workspace_name(workspace.workspace_name());
        pollster::block_on(git::import_refs(tx.repo_mut(), &options)).map_err(mutation_err)?;
        if tx.repo().has_changes() {
            // Auto-tracked remote bookmarks can create local ones; a
            // colocated Git repo sees them as branches right away.
            git::export_refs(tx.repo_mut()).map_err(mutation_err)?;
            pollster::block_on(tx.commit("import git refs")).map_err(mutation_err)?;
        }
        // One deviation: the CLI also writes a repo-level `trunk()` alias
        // for the remote's default branch. Jiji's default `trunk()` already
        // covers main/master/trunk, and a repo-scoped config file lives in
        // jj's own user config directory, which Jiji only reads.
        Ok(())
    }

    fn refresh_with(&self, path: &Path, view: &SnapshotView) -> Result<RepoSnapshot, BackendError> {
        let (write, mut workspace, repo) = self.load_repo_for_write(path)?;
        // A stale workspace cannot sync (mutations keep refusing it), but
        // it must still open read-only — a viewer that errors out is worse
        // than a snapshot that lags the disk. `update_stale_workspace` is
        // the recovery.
        let repo = match sync_workspace(&mut workspace, repo.clone()) {
            Ok(repo) => repo,
            Err(BackendError::StaleWorkspace(reason)) => {
                tracing::warn!(reason, "workspace is stale; serving read-only snapshot");
                repo
            }
            Err(err) => return Err(err),
        };
        // Building reads only the repo already loaded; other writers need
        // not wait for it.
        drop(write);
        build_snapshot(&workspace, &repo, view, &self.operations)
    }

    fn watch(
        &self,
        path: &Path,
        on_change: Box<dyn Fn(Option<String>) + Send + 'static>,
    ) -> Result<Option<crate::watch::RepoWatcher>, BackendError> {
        // Loading the workspace resolves the real `.jj/repo` location (it
        // lives outside the root in non-default workspaces) and gives the
        // store for the same base gitignores snapshots use.
        let (workspace, repo) = self.load_repo_at_head(path)?;
        let base_ignores = base_ignores(repo.store()).map_err(snapshot_err)?;
        let git = git::get_git_backend(repo.store()).ok()
            .and_then(|git| git.open_git_repo_at_workdir(workspace.workspace_root()).ok());
        let heads = repo.op_heads_store().clone();
        crate::watch::RepoWatcher::start(
            workspace.workspace_root(),
            workspace.repo_path(),
            git.as_ref().map(|g| (g.git_dir(), g.common_dir())),
            base_ignores,
            Box::new(move |ops_only| {
                let head = ops_only.then(|| pollster::block_on(heads.get_op_heads()));
                on_change(match head.as_ref() {
                    Some(Ok(ids)) if ids.len() == 1 => Some(short_operation_id(&ids[0])),
                    _ => None,
                });
            }),
        )
        .map(Some)
    }

    fn change_detail(&self, path: &Path, change_id: &str) -> Result<ChangeDetail, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        build_change_detail(&repo, change_id)
    }

    fn change_diff(&self, path: &Path, change_id: &str) -> Result<ChangeDiff, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        build_change_diff(&repo, change_id, LineCompareMode::Exact)
    }

    fn compare_diff(
        &self,
        path: &Path,
        from_change_id: &str,
        to_change_id: &str,
    ) -> Result<ChangeDiff, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        build_compare_diff(
            &repo,
            from_change_id,
            to_change_id,
            LineCompareMode::Exact,
            Comparison::Trees,
        )
    }

    fn interdiff(&self, path: &Path, from: &str, to: &str) -> Result<ChangeDiff, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        build_compare_diff(&repo, from, to, LineCompareMode::Exact, Comparison::Edits)
    }

    fn diff_at_operation(
        &self,
        path: &Path,
        operation_id: &str,
        from: Option<&str>,
        to: &str,
        ignore_whitespace: bool,
    ) -> Result<ChangeDiff, BackendError> {
        let (_workspace, mut repo) = self.load_repo_at_head(path)?;
        // Usually the graph still shows the head. If another client
        // advanced it, resolve both change IDs in the graph's original view.
        if short_operation_id(repo.op_id()) != operation_id {
            let operation = resolve_operation(&repo, operation_id)?;
            repo = pollster::block_on(repo.loader().load_at(&operation)).map_err(snapshot_err)?;
        }
        let mode = if ignore_whitespace {
            LineCompareMode::IgnoreAllSpace
        } else {
            LineCompareMode::Exact
        };
        match from {
            Some(from) => build_compare_diff(&repo, from, to, mode, Comparison::Workbench),
            None => build_change_diff(&repo, to, mode),
        }
    }

    fn search_history(&self, path: &Path, query: &str) -> Result<HistorySearch, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        build_history_search(&repo, query)
    }

    fn change_evolog(&self, path: &Path, change_id: &str) -> Result<ChangeEvolog, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        build_change_evolog(&repo, change_id)
    }

    fn file_annotate(
        &self,
        path: &Path,
        change_id: &str,
        file_path: &str,
    ) -> Result<FileAnnotation, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        build_file_annotation(&repo, change_id, file_path)
    }

    fn edit_metadata(
        &self,
        path: &Path,
        change_id: &str,
        edit: MetadataEdit<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        if let MetadataEdit::SeparateCopy { operation } = edit {
            check_operation(&repo, Some(operation), "divergent copies")?;
        }
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;
        let mut tx = repo.start_transaction();
        let builder = tx.repo_mut().rewrite_commit(&commit).block_on();
        let (builder, verb, summary) = match edit {
            MetadataEdit::Describe(text) => {
                let text = complete_newline(text.trim_end());
                if text == commit.description() {
                    return Ok(MutationOutcome {
                        operation_id: None,
                        summary: format!("{change_id} already has this description"),
                        target_change: Some(change_id.to_owned()),
                    });
                }
                (
                    builder.set_description(&text),
                    "describe",
                    format!("Described {change_id}"),
                )
            }
            MetadataEdit::SeparateCopy { .. } => {
                if !is_divergent(repo.as_ref(), &commit) {
                    return Err(BackendError::MutationFailed(
                        "This copy is no longer divergent.".into(),
                    ));
                }
                (
                    builder.generate_new_change_id(),
                    "update change id of",
                    format!("Gave copy {change_id} its own change ID"),
                )
            }
        };
        let new_commit = builder.write().block_on().map_err(mutation_err)?;
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("{verb} commit {}", commit.id().hex()),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: Some(display_id(new_repo.as_ref(), &new_commit)),
        })
    }

    fn new_change(
        &self,
        path: &Path,
        parent_change_id: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let parent = resolve_change_commit_for_mutation(&repo, parent_change_id)?;
        // Deliberately no immutability gate: a new child rewrites nothing,
        // and starting work on top of trunk is the canonical jj workflow.
        let ws_name = workspace.workspace_name().to_owned();
        let mut tx = repo.start_transaction();
        let new_wc = pollster::block_on(tx.repo_mut().check_out(ws_name, &parent))
            .map_err(mutation_err)?;
        let new_repo = finish_mutation(&mut workspace, &repo, tx, "new empty commit".to_owned())?;
        let new_id = short_change_id(new_repo.as_ref(), &new_wc);
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Started {new_id} on {parent_change_id}"),
            target_change: Some(new_id),
        })
    }

    fn new_merge_change(
        &self,
        path: &Path,
        request: &NewMergeRequest<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let ws_name = workspace.workspace_name().to_owned();

        // Deliberately no immutability gate, as in `new_change`: a merge
        // rewrites none of its parents, and trunk is the usual second one.
        let parents: Vec<Commit> = request
            .parents
            .iter()
            .map(|id| resolve_change_commit_for_mutation(&repo, id))
            .collect::<Result<_, _>>()?;
        check_merge_parents(repo.as_ref(), request.parents, &parents)?;

        // A bookmark only ever moves up from the first parent onto the
        // merge: one that is somewhere else by now is not moved sideways.
        let first = &parents[0];
        let mut bookmarks: Vec<String> = Vec::new();
        for name in request.move_bookmarks {
            let name = name.trim();
            let target = repo.view().get_local_bookmark(RefName::new(name));
            if target.is_absent() {
                return Err(BackendError::BookmarkMissing(name.to_owned()));
            }
            if !target.is_resolved() {
                return Err(BackendError::MutationFailed(format!(
                    "bookmark \u{201c}{name}\u{201d} is conflicted; repoint it before \
                     moving it onto a merge"
                )));
            }
            if target.as_normal() != Some(first.id()) {
                return Err(BackendError::MutationFailed(format!(
                    "{name} is no longer on {}",
                    request.parents[0]
                )));
            }
            if !bookmarks.iter().any(|b| b == name) {
                bookmarks.push(name.to_owned());
            }
        }

        let mut tx = repo.start_transaction();
        // Resolves what it can; what it cannot stays in the tree as a
        // conflict, and the change is made all the same.
        let tree = pollster::block_on(merge_commit_trees(tx.repo(), &parents))
            .map_err(mutation_err)?;
        let parent_ids = parents.iter().map(|parent| parent.id().clone()).collect();
        let merge = pollster::block_on(
            tx.repo_mut()
                .new_commit(parent_ids, tree)
                .set_description(complete_newline(request.description.trim_end()))
                .write(),
        )
        .map_err(mutation_err)?;
        let has_conflict = merge.has_conflict();
        if has_conflict {
            // To be resolved in place, as after `jj new A B`.
            pollster::block_on(tx.repo_mut().edit(ws_name, &merge)).map_err(mutation_err)?;
        } else {
            // Finished as it is: the working copy is a new empty change
            // on top of it, as after `jj commit`.
            pollster::block_on(tx.repo_mut().check_out(ws_name, &merge)).map_err(mutation_err)?;
        }
        for name in &bookmarks {
            tx.repo_mut().set_local_bookmark_target(
                RefName::new(name.as_str()),
                RefTarget::normal(merge.id().clone()),
            );
        }
        let new_repo =
            finish_mutation(&mut workspace, &repo, tx, "new merge commit".to_owned())?;

        let merge_id = short_change_id(new_repo.as_ref(), &merge);
        let mut summary = format!("Started merge {merge_id} on {}", name_list(request.parents));
        if !bookmarks.is_empty() {
            summary.push_str(&format!(", moved {}", name_list(&bookmarks)));
        }
        if has_conflict {
            summary.push_str(", with conflicts");
        }
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: Some(merge_id),
        })
    }

    fn edit_change(&self, path: &Path, change_id: &str) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        let ws_name = workspace.workspace_name().to_owned();
        if repo.view().get_wc_commit_id(&ws_name) == Some(commit.id()) {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{change_id} is already the working copy"),
                target_change: Some(change_id.to_owned()),
            });
        }
        check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;
        let mut tx = repo.start_transaction();
        // `edit` also abandons the old working-copy commit when it is
        // discardable (empty, undescribed, childless), like the CLI.
        pollster::block_on(tx.repo_mut().edit(ws_name, &commit)).map_err(mutation_err)?;
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("edit commit {}", commit.id().hex()),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Editing {change_id}"),
            target_change: Some(change_id.to_owned()),
        })
    }

    fn abandon_at_operation(
        &self,
        path: &Path,
        change_ids: &[String],
        operation_id: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        self.abandon_set(path, change_ids, false, operation_id)
    }

    fn abandon_landed(
        &self,
        path: &Path,
        commits: &[String],
    ) -> Result<MutationOutcome, BackendError> {
        self.abandon_set(path, commits, true, None)
    }

    fn squash_changes(
        &self,
        path: &Path,
        sources: &[String],
        operation_id: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        check_operation(&repo, operation_id, "squash")?;
        let commits = rebase::chain(&repo, sources)?;
        let [parent_id] = commits[commits.len() - 1].parent_ids() else {
            return Err(BackendError::MutationFailed(
                "Squash needs a single parent.".into(),
            ));
        };
        let parent = repo.store().get_commit(parent_id).map_err(snapshot_err)?;
        let parent_display = display_id(repo.as_ref(), &parent);
        // Immutability includes ancestors, so a mutable destination proves
        // every descendant in the verified chain is mutable too.
        check_mutable(&workspace, repo.as_ref(), &parent, &parent_display)?;

        // On a linear run the tip already has the exact result, including
        // conflicts and file modes. Record every predecessor like jj squash.
        let tip = commits[0].tree();
        let mut tx = repo.start_transaction();
        for source in &commits {
            tx.repo_mut().record_abandoned_commit(source);
        }
        let ordered = || std::iter::once(&parent).chain(commits.iter().rev());
        let combined = squash_description(ordered().map(Commit::description));
        let new_parent = tx
            .repo_mut()
            .rewrite_commit(&parent)
            .block_on()
            .set_tree(tip)
            .set_predecessors(ordered().map(|c| c.id().clone()).collect())
            .set_description(complete_newline(&combined))
            .write()
            .block_on()
            .map_err(mutation_err)?;
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("squash commits into {}", parent_id.hex()),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Squashed {} into {parent_display}", sources.join(", ")),
            // The parent was rewritten; recompute its id in case its change
            // is divergent (commit-id-keyed nodes move with the rewrite).
            target_change: Some(display_id(new_repo.as_ref(), &new_parent)),
        })
    }

    fn restore_file(
        &self,
        path: &Path,
        change_id: &str,
        file_path: &str,
        hunks: Option<&[SplitHunk]>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;

        let repo_path = RepoPathBuf::from_internal_string(file_path).map_err(|err| {
            BackendError::MutationFailed(format!("invalid path {file_path}: {err}"))
        })?;
        let matcher = FilesMatcher::new([&repo_path]);
        let parent_tree =
            pollster::block_on(commit.parent_tree(repo.index())).map_err(snapshot_err)?;
        let commit_tree = commit.tree();
        let copies = change_copy_records(&repo, &commit, Some(std::slice::from_ref(&repo_path)))?;
        let mut diff = parent_tree.diff_with_copies(&commit_tree, &matcher, &copies);
        let entry = pollster::block_on(diff.next());
        let mut whole_paths = vec![&repo_path];
        if let Some(entry) = &entry {
            entry.values.as_ref().map_err(snapshot_err)?;
            if let Some((source, CopyOperation::Rename)) = &entry.path.source {
                whole_paths.push(source);
            }
        }
        let whole_matcher = FilesMatcher::new(whole_paths);

        // With a hunk selection the file rebuilds in place: its current
        // content with just those hunks reverted — the parent side with
        // the unchosen hunks still applied. Coordinates verify against a
        // freshly derived diff exactly like a hunk split. A selection
        // covering every hunk stays on the whole-file path below, which
        // also reverts a mode flip and deletes a file the change added.
        let mut rebuilt: Option<(Vec<u8>, bool, CopyId)> = None;
        if let Some(wanted) = hunks {
            if wanted.is_empty() {
                return Err(BackendError::MutationFailed(format!(
                    "no hunks selected in {file_path}"
                )));
            }
            // No diff entry: the file no longer changes anything here, so
            // whatever diff the selection came from is gone.
            let Some(entry) = entry else {
                return Err(BackendError::MutationFailed(format!(
                    "the diff of {file_path} no longer matches the selected \
                     hunks — the change moved; refresh and try again"
                )));
            };
            let (splice, executable, copy_id) = pollster::block_on(splice_file(
                &parent_tree, &commit_tree, entry, wanted, false,
            ))?;
            if !splice.all {
                rebuilt = Some((splice.content, executable, copy_id));
            }
        }
        // How the outcome reads: the hunk phrase only when a true subset
        // was discarded — an all-hunks selection is the whole file.
        let what = match (&rebuilt, hunks) {
            (Some(_), Some(wanted)) => Some(hunks_phrase(wanted.len())),
            _ => None,
        };

        let new_tree = match rebuilt {
            // The parent tree's version of the path replaces the commit's —
            // the file's diff disappears from the change (removed entirely
            // when the change added it).
            None => pollster::block_on(restore_tree(
                &parent_tree,
                &commit_tree,
                "parents".to_owned(),
                format!("commit {}", commit.id().hex()),
                &whole_matcher,
            ))
            .map_err(mutation_err)?,
            Some((content, executable, copy_id)) => {
                let id = pollster::block_on(
                    repo.store().write_file(&repo_path, &mut content.as_slice()),
                )
                .map_err(mutation_err)?;
                let mut builder = MergedTreeBuilder::new(commit_tree.clone());
                builder.set_or_remove(
                    repo_path.clone(),
                    Some(TreeValue::File {
                        id,
                        executable,
                        copy_id,
                    }),
                );
                pollster::block_on(builder.write_tree()).map_err(mutation_err)?
            }
        };
        let target = display_id(repo.as_ref(), &commit);
        if new_tree.tree_ids() == commit_tree.tree_ids() {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{file_path} is already unchanged in {target}"),
                target_change: Some(target),
            });
        }
        check_unselected_paths(&commit_tree, &new_tree, &whole_matcher)?;
        let mut tx = repo.start_transaction();
        let new_commit = pollster::block_on(
            tx.repo_mut()
                .rewrite_commit(&commit)
                .block_on()
                .set_tree(new_tree)
                .write(),
        )
        .map_err(mutation_err)?;
        let op_description = match &what {
            Some(phrase) => {
                format!("restore {phrase} of {file_path} in commit {}", commit.id().hex())
            }
            None => format!("restore {file_path} in commit {}", commit.id().hex()),
        };
        let new_repo = finish_mutation(&mut workspace, &repo, tx, op_description)?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: match &what {
                Some(phrase) => format!("Discarded {phrase} of {file_path} in {target}"),
                None => format!("Discarded changes to {file_path} in {target}"),
            },
            target_change: Some(display_id(new_repo.as_ref(), &new_commit)),
        })
    }

    fn restore_change_version(
        &self,
        path: &Path,
        change_id: &str,
        commit_id: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;

        // The version must come from this change's own predecessor chain —
        // anything else is a stale panel (the change was rewritten again)
        // or a mixup, and writing an unrelated tree would silently clobber
        // the change. Same bound as the evolog answer, so every version a
        // panel can show verifies.
        let version_id = resolve_commit_id(&repo, commit_id)?.ok_or_else(|| {
            BackendError::MutationFailed(format!(
                "there is no version {commit_id} of {change_id} — refresh and try again"
            ))
        })?;
        let mut in_chain = version_id == *commit.id();
        if !in_chain {
            let walk = evolution::walk_predecessors(&repo, std::slice::from_ref(commit.id()));
            for entry in blocking_iter(walk).take(MAX_EVOLOG_ENTRIES) {
                let entry = entry.map_err(snapshot_err)?;
                if *entry.commit.id() == version_id {
                    in_chain = true;
                    break;
                }
            }
        }
        if !in_chain {
            return Err(BackendError::MutationFailed(format!(
                "{commit_id} is not an earlier version of {change_id} — refresh and try again"
            )));
        }

        let version = repo.store().get_commit(&version_id).map_err(snapshot_err)?;
        // Replay the edits on today's parents, just like the evolution diff.
        // Using the old tree directly would undo unrelated upstream changes.
        let new_description = version.description().to_owned();
        let version_tree = pollster::block_on(rebase_to_dest_parent(
            repo.index(),
            std::slice::from_ref(&version),
            &commit,
        ))
        .map_err(mutation_err)?;
        if version_tree.tree_ids() == commit.tree().tree_ids()
            && new_description == commit.description()
        {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{change_id} is already at version {commit_id}"),
                target_change: Some(change_id.to_owned()),
            });
        }

        let mut tx = repo.start_transaction();
        let new_commit = pollster::block_on(
            tx.repo_mut()
                .rewrite_commit(&commit)
                .block_on()
                .set_tree(version_tree)
                .set_description(new_description)
                .write(),
        )
        .map_err(mutation_err)?;
        // No jj CLI verb to pin against (`jj evolog` is read-only), so the
        // op description is Jiji's own.
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!(
                "restore commit {} to version {}",
                commit.id().hex(),
                version.id().hex()
            ),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!(
                "Restored {change_id} to version {}",
                short_commit_id(new_repo.as_ref(), version.id())
            ),
            target_change: Some(display_id(new_repo.as_ref(), &new_commit)),
        })
    }

    fn duplicate_change(
        &self,
        path: &Path,
        change_id: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        // Deliberately no immutability gate: the copy is a new mutable
        // change beside the original; nothing is rewritten.
        let mut tx = repo.start_transaction();
        let stats = pollster::block_on(duplicate_commits_onto_parents(
            tx.repo_mut(),
            &[commit.id().clone()],
            &HashMap::new(),
        ))
        .map_err(mutation_err)?;
        let duplicate = stats
            .duplicated_commits
            .values()
            .next()
            .cloned()
            .ok_or_else(|| {
                BackendError::MutationFailed(format!("nothing was duplicated for {change_id}"))
            })?;
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("duplicate commit {}", commit.id().hex()),
        )?;
        let new_id = display_id_of(new_repo.as_ref(), duplicate.id())?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Duplicated {change_id} as {new_id}"),
            // Selection moves to the copy — the thing the user just made.
            target_change: Some(new_id),
        })
    }

    fn revert_change(&self, path: &Path, change_id: &str) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        // Deliberately no immutability gate: the back-out is a new change
        // on `@`; nothing is rewritten, and reverting landed work is the
        // point.
        let wc_commit_id = repo
            .view()
            .get_wc_commit_id(workspace.workspace_name())
            .cloned()
            .ok_or_else(|| {
                BackendError::MutationFailed(
                    "this workspace has no working copy to revert onto".to_owned(),
                )
            })?;
        let wc_commit = repo.store().get_commit(&wc_commit_id).map_err(snapshot_err)?;

        // `jj revert -r <rev> -o @`: the back-out tree is a three-way merge
        // that applies the reverse of the target's diff (its tree as base,
        // its parents' tree as the side) onto the working copy; the labels
        // name the sides in conflict markers when that merge conflicts.
        let old_base_tree =
            pollster::block_on(commit.parent_tree(repo.index())).map_err(snapshot_err)?;
        let parents_label =
            pollster::block_on(commit.parents_conflict_label()).map_err(snapshot_err)?;
        let new_tree = pollster::block_on(MergedTree::merge(Merge::from_vec(vec![
            (
                wc_commit.tree(),
                format!("{} (revert destination)", wc_commit.conflict_label()),
            ),
            (
                commit.tree(),
                format!("{} (reverted revision)", commit.conflict_label()),
            ),
            (
                old_base_tree,
                format!("{parents_label} (parents of reverted revision)"),
            ),
        ])))
        .map_err(mutation_err)?;

        // The CLI's default `templates.revert_description`, expanded.
        let description = format!(
            "Revert \"{}\"\n\nThis reverts commit {}.\n",
            commit.description().lines().next().unwrap_or(""),
            commit.id().hex()
        );
        let mut tx = repo.start_transaction();
        let new_commit = pollster::block_on(
            tx.repo_mut()
                .new_commit(vec![wc_commit_id], new_tree)
                .set_description(description)
                .write(),
        )
        .map_err(mutation_err)?;
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("revert commit {}", commit.id().hex()),
        )?;
        let new_id = display_id_of(new_repo.as_ref(), new_commit.id())?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Reverted {change_id} as {new_id}"),
            // Selection moves to the back-out — the thing the user just made.
            target_change: Some(new_id),
        })
    }

    fn preview_absorb(
        &self,
        path: &Path,
        change_id: &str,
        operation: &str,
    ) -> Result<AbsorbPreview, BackendError> {
        let (workspace, repo) = self.load_repo_at_head(path)?;
        check_operation(&repo, Some(operation), "absorb plan")?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        let base = commit
            .parent_tree(repo.index())
            .block_on()
            .map_err(snapshot_err)?;
        let (_, selected) = plan_absorb(&workspace, &repo, commit.clone(), change_id)?;
        let mut claimed = base.clone();
        let mut targets = Vec::new();
        let mut selections: Vec<_> = selected.target_commits.into_iter().collect();
        selections.sort_by(|(a, _), (b, _)| a.cmp(b));
        let multiple = selections.len() > 1;
        for (id, builder) in selections {
            let dest = repo.store().get_commit(&id).map_err(snapshot_err)?;
            // Each selected tree starts at the source's parent, independently
            // of all the others. Combine their patches to expose leftovers.
            let tree = builder.write_tree().block_on().map_err(snapshot_err)?;
            let (mut file_labels, more) = differing_paths(&base, &tree);
            if multiple {
                for name in &mut file_labels {
                    if let Some(lines) = absorb_lines(&base, &tree, name) {
                        name.push_str(&lines);
                    }
                }
            }
            claimed = reapply(&claimed, &base, &tree)?;
            targets.push(AbsorbTarget {
                id: display_id(repo.as_ref(), &dest),
                summary: dest
                    .description()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .to_owned(),
                file_labels,
                more,
            });
        }
        targets.sort_by(|a, b| a.id.cmp(&b.id));
        let (remaining, more) = differing_paths(&claimed, &commit.tree());
        Ok(AbsorbPreview {
            operation: operation.to_owned(),
            targets,
            remaining,
            more,
        })
    }

    fn absorb_at_operation(
        &self,
        path: &Path,
        change_id: &str,
        preview: Option<&AbsorbPreview>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        check_operation(&repo, preview.map(|p| p.operation.as_str()), "absorb plan")?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        let (source, selected) = plan_absorb(&workspace, &repo, commit, change_id)?;
        // The immutable heads configuration can change without a jj operation.
        if let Some(plan) = preview {
            let mut ids = selected
                .target_commits
                .keys()
                .map(|id| display_id_of(repo.as_ref(), id))
                .collect::<Result<Vec<_>, _>>()?;
            ids.sort();
            if ids.iter().ne(plan.targets.iter().map(|t| &t.id)) {
                return Err(BackendError::MutationFailed(
                    "The destinations changed. Preview Absorb again.".into(),
                ));
            }
        }
        let destination_count = selected.target_commits.len();
        let mut tx = repo.start_transaction();
        let stats =
            pollster::block_on(absorb_hunks(tx.repo_mut(), &source, selected.target_commits))
                .map_err(mutation_err)?;
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("absorb changes into {destination_count} commits"),
        )?;
        let kept = stats.rewritten_source.is_some();
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!(
                "Absorbed changes from {change_id} into {destination_count} ancestor \
                 change{}{}",
                if destination_count == 1 { "" } else { "s" },
                if kept {
                    " — kept the source change"
                } else {
                    ""
                },
            ),
            // The rewritten source keeps the selection when it survives;
            // a fully absorbed source is abandoned and the selection
            // falls back like any removed node's.
            target_change: stats
                .rewritten_source
                .as_ref()
                .map(|c| display_id(new_repo.as_ref(), c)),
        })
    }

    fn split_change(
        &self,
        path: &Path,
        change_id: &str,
        selection: &[SplitSelection],
        description: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        let change_id = display_id(repo.as_ref(), &commit);
        check_mutable(&workspace, repo.as_ref(), &commit, &change_id)?;

        let selected = select_changes(&repo, &commit, &change_id, selection)?;
        // The curated deviation documented on the trait: a split may not
        // cover every change — the CLI warns and leaves an empty half
        // behind, but from a plan panel that is always a mistake.
        if selected.tree.tree_ids() == commit.tree_ids() {
            return Err(BackendError::MutationFailed(format!(
                "the selection covers every change in {change_id}; \
                 there would be nothing left to split off"
            )));
        }
        let commit_tree = commit.tree();

        let mut tx = repo.start_transaction();
        // The selected files stay in the change itself: same change id, the
        // new description.
        let first = pollster::block_on(
            tx.repo_mut()
                .rewrite_commit(&commit)
                .block_on()
                .set_tree(selected.tree)
                .set_description(complete_newline(description.trim_end()))
                .write(),
        )
        .map_err(mutation_err)?;
        // The remainder is a new change directly on top with the original
        // tree, description, and author. Recording it as *the* rewrite of
        // the split commit is what routes bookmarks, descendants, and the
        // working copy to it — jj's split rule.
        let second = pollster::block_on(
            tx.repo_mut()
                .rewrite_commit(&commit)
                .block_on()
                .set_parents(vec![first.id().clone()])
                .set_tree(commit_tree)
                .generate_new_change_id()
                .write(),
        )
        .map_err(mutation_err)?;
        tx.repo_mut()
            .set_rewritten_commit(commit.id().clone(), second.id().clone());
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("split commit {}", commit.id().hex()),
        )?;
        let first_id = display_id_of(new_repo.as_ref(), first.id())?;
        let second_id = display_id_of(new_repo.as_ref(), second.id())?;
        let kept = files_phrase(selected.whole_files, selected.partial_files);
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Split {change_id}: kept {kept}, the rest moved to {second_id}"),
            // Selection stays on the carved-out half — the change the user
            // just described, which keeps the change id (recomputed in case
            // the rewrite left it divergent).
            target_change: Some(first_id),
        })
    }

    fn squash_into(
        &self,
        path: &Path,
        change_id: &str,
        selection: &[SplitSelection],
        destination_id: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        let change_id = display_id(repo.as_ref(), &commit);
        check_mutable(&workspace, repo.as_ref(), &commit, &change_id)?;
        let destination = resolve_change_commit_for_mutation(&repo, destination_id)?;
        if destination.id() == commit.id() {
            return Err(BackendError::MutationFailed(format!(
                "cannot move changes from {change_id} into itself"
            )));
        }
        let destination_display = display_id(repo.as_ref(), &destination);
        check_mutable(&workspace, repo.as_ref(), &destination, &destination_display)?;

        let selected = select_changes(&repo, &commit, &change_id, selection)?;
        let moved = files_phrase(selected.whole_files, selected.partial_files);
        let source = CommitWithSelection {
            commit: commit.clone(),
            selected_tree: selected.tree,
            parent_tree: selected.parent_tree,
        };

        let mut tx = repo.start_transaction();
        // jj's own squash engine: a partial selection rewrites the source
        // with the inverse of the selected diff, a full one abandons it
        // (bookmarks land on its parent, an emptied working copy respawns —
        // handled by the descendant rebase below), a destination sitting
        // above the source is rebased first, and the content arrives as a
        // labeled tree merge so a non-applying move records a first-class
        // conflict.
        let squashed = pollster::block_on(squash_commits(
            tx.repo_mut(),
            std::slice::from_ref(&source),
            &destination,
            false,
        ))
        .map_err(mutation_err)?;
        let Some(squashed) = squashed else {
            // Unreachable after the changes-nothing refusal; mirror the
            // CLI's "Nothing changed" just in case.
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("Nothing to move from {change_id}"),
                target_change: Some(change_id),
            });
        };
        let abandoned = !squashed.abandoned_commits.is_empty();
        let mut builder = squashed.commit_builder;
        if abandoned {
            // The CLI prompts with the combined text in an editor; Jiji's
            // curated combining (destination first, empty sides yield the
            // other) is the same rule squash_change already applies.
            builder = builder.set_description(complete_newline(&squash_description([
                destination.description(),
                commit.description(),
            ])));
        }
        let new_destination = pollster::block_on(builder.write()).map_err(mutation_err)?;

        // Rebase descendants here (finish_mutation's own pass then has
        // nothing left) to learn where the rewritten source lands: a source
        // above its destination is rewritten a second time by this pass.
        let mut source_now = if abandoned {
            None
        } else {
            tx.repo().new_parents(std::slice::from_ref(commit.id())).into_iter().next()
        };
        pollster::block_on(tx.repo_mut().rebase_descendants_with_options(
            &RevsetExpression::none(),
            &RebaseOptions::default(),
            |old_commit, rebased| {
                if Some(old_commit.id()) == source_now.as_ref() {
                    if let RebasedCommit::Rewritten(new_commit) = rebased {
                        source_now = Some(new_commit.id().clone());
                    }
                }
            },
        ))
        .map_err(mutation_err)?;

        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("squash commits into {}", destination.id().hex()),
        )?;
        // Selection follows the destination when the source dissolved into
        // it; a partial move stays on the rewritten source so peeling more
        // pieces off continues where the user was.
        let target = match source_now {
            Some(source_id) => display_id_of(new_repo.as_ref(), &source_id)?,
            None => display_id_of(new_repo.as_ref(), new_destination.id())?,
        };
        let summary = if abandoned {
            format!(
                "Moved everything in {change_id} into {destination_display}; \
                 the emptied change was abandoned"
            )
        } else {
            format!("Moved {moved} from {change_id} into {destination_display}")
        };
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: Some(target),
        })
    }

    fn rebase_onto_trunk(
        &self,
        path: &Path,
        remote: &str,
        trunk: &str,
        change_id: &str,
        landed: &[String],
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        // What is left of a stack moves onto trunk although someone
        // else's branch holds it: the part below it has landed, and its
        // own pull requests have to show what is left.
        check_not_settled(&workspace, repo.as_ref(), &commit, change_id)?;
        // The commit `landed_check` judges landings against, so a stack
        // is rebuilt on what was checked.
        let trunk = landing_trunk(repo.as_ref(), remote, trunk)
            .map_err(BackendError::MutationFailed)?;
        let trunk_label = display_id_of(repo.as_ref(), &trunk)?;
        let landed: Vec<CommitId> = landed
            .iter()
            .filter_map(|id| resolve_commit_id(&repo, id).transpose())
            .collect::<Result<_, _>>()?;
        // Trunk takes the place of every parent that landed: the ones the
        // caller names, and any that are part of trunk already (a segment
        // a merge commit landed, or an older trunk commit). Every other
        // parent stays. `jj rebase -s` would put the change on the
        // destination alone, and a change that merges a side branch in
        // would lose that branch's content from its tree.
        let mut parents: Vec<CommitId> = Vec::new();
        let mut moved = false;
        for parent in commit.parent_ids() {
            let off = landed.contains(parent) || is_ancestor(repo.as_ref(), parent, &trunk);
            let onto = if off { &trunk } else { parent };
            moved |= off;
            if !parents.contains(onto) {
                parents.push(onto.clone());
            }
        }
        if !moved {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{change_id} no longer sits on a landed change; it was left where it is"),
                target_change: Some(change_id.to_owned()),
            });
        }
        // Someone else's commits above the change: those of a branch
        // that is no bookmark here, under no local bookmark. (A commit
        // above the change that is immutable for a reason of its own, a
        // tag for one, makes the change itself settled, and the check
        // above has refused.) A rebase carries every descendant along, and
        // theirs are not this repository's to rewrite. Those that nothing
        // of the user's sits on are hidden here first, so the rebase does
        // not reach them; their branch on the remote stays where it is,
        // on the commits this rebase replaces. (One the user built on
        // moves with that work: it could not stay behind.)
        //
        // Each set is asked for by the ids of the one before. A revset
        // that names a hidden commit is evaluated as if that commit were
        // visible, and `immutable_heads()` names one whenever a remote
        // bookmark points at a commit hidden here (their branch, after an
        // earlier round of this). Descendants taken in the same
        // expression would then include what is hidden.
        let above: Vec<_> = all_revisions(
            RevsetExpression::commits(vec![commit.id().clone()]).descendants(),
            repo.as_ref(),
        )?;
        let theirs: HashSet<_> = all_revisions(
            RevsetExpression::commits(above.clone())
                .intersection(&someone_elses_expression(&workspace, repo.as_ref())?),
            repo.as_ref(),
        )?;
        let ours: Vec<CommitId> = above
            .into_iter()
            .filter(|id| !theirs.contains(id))
            .collect();
        let hidden: Vec<_> = all_revisions(
            RevsetExpression::commits(theirs.into_iter().collect())
                .minus(&RevsetExpression::commits(ours).ancestors()),
            repo.as_ref(),
        )?;
        let resting = if hidden.is_empty() {
            Vec::new()
        } else {
            branches_resting_on(repo.as_ref(), &hidden)?
        };
        let mut tx = repo.start_transaction();
        if !hidden.is_empty() {
            for id in &hidden {
                let theirs = tx.repo().store().get_commit(id).map_err(snapshot_err)?;
                tx.repo_mut().record_abandoned_commit(&theirs);
            }
            pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;
        }
        let stats = pollster::block_on(move_commits(
            tx.repo_mut(),
            &MoveCommitsLocation {
                new_parent_ids: parents,
                new_child_ids: vec![],
                target: MoveCommitsTarget::Roots(vec![commit.id().clone()]),
            },
            &RebaseOptions::default(),
        ))
        .map_err(mutation_err)?;
        if stats.num_rebased_targets == 0 && stats.num_rebased_descendants == 0 {
            // Everything was already in place; like the CLI, record nothing.
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{change_id} is already on {trunk_label}"),
                target_change: Some(change_id.to_owned()),
            });
        }
        let rewritten = match stats.rebased_commits.get(commit.id()) {
            Some(jj_lib::rewrite::RebasedCommit::Rewritten(new_commit)) => Some(new_commit.clone()),
            _ => None,
        };
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("rebase commit {} and descendants onto trunk", commit.id().hex()),
        )?;
        let target_change = match rewritten {
            Some(new_commit) => display_id(new_repo.as_ref(), &new_commit),
            None => change_id.to_owned(),
        };
        let descendants = stats.num_rebased_targets.saturating_sub(1);
        let mut summary = if descendants == 0 {
            format!("Rebased {change_id} onto {trunk_label}")
        } else {
            format!(
                "Rebased {change_id} and {descendants} descendant{} onto {trunk_label}",
                if descendants == 1 { "" } else { "s" }
            )
        };
        if !resting.is_empty() {
            summary.push_str(&format!(
                "; {} still {} on the commits this replaced and {} left as {}",
                name_list(&resting),
                if resting.len() == 1 { "builds" } else { "build" },
                if resting.len() == 1 { "was" } else { "were" },
                if resting.len() == 1 { "it is" } else { "they are" },
            ));
        }
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: Some(target_change),
        })
    }

    fn branches_resting_on(
        &self,
        path: &Path,
        commits: &[String],
    ) -> Result<Vec<String>, BackendError> {
        let (workspace, repo) = self.load_repo_at_head(path)?;
        // Ids that name nothing here any more rest under nothing.
        let mut known: Vec<CommitId> = commits
            .iter()
            .filter_map(|id| resolve_commit_id(&repo, id).transpose())
            .collect::<Result<_, _>>()?;
        if known.is_empty() {
            return Ok(Vec::new());
        }
        // What is part of trunk's history is under every branch made
        // since, and none of them rests on it in this sense. (A commit
        // that landed with its own id, and trunk's copy of a change that
        // landed by a rebase merge, which keeps the change id.)
        let trunk_history = resolve_revset_text(&workspace, repo.as_ref(), "::present(trunk())")
            .map_err(BackendError::RevsetInvalid)?;
        let in_trunk: HashSet<CommitId> = RevsetExpression::commits(known.clone())
            .intersection(&trunk_history)
            .evaluate(repo.as_ref())
            .map_err(snapshot_err)?
            .iter_blocking()
            .collect::<Result<_, _>>()
            .map_err(snapshot_err)?;
        known.retain(|id| !in_trunk.contains(id));
        if known.is_empty() {
            return Ok(Vec::new());
        }
        branches_resting_on(repo.as_ref(), &known)
    }

    fn preview_rebase(
        &self,
        path: &Path,
        operation_id: &str,
        request: &RebaseRequest,
    ) -> Result<Option<RebasePreview>, BackendError> {
        let (workspace, repo) = self.load_repo_at_head(path)?;
        if short_operation_id(repo.op_id()) != operation_id {
            return Err(BackendError::SnapshotFailed(
                "The repository changed. Refresh to check this rebase.".into(),
            ));
        }
        let inputs = rebase::inputs(&workspace, &repo, request)?;
        rebase::preview(&workspace, &repo, inputs).map(Some)
    }

    fn rebase_at_operation(
        &self,
        path: &Path,
        request: &RebaseRequest,
        operation_id: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        check_operation(&repo, operation_id, "rebase")?;
        let rebase::Inputs {
            root: commit,
            selected,
            parents,
            children,
        } = rebase::inputs(&workspace, &repo, request)?;
        let change_id = &request.sources[selected.len() - 1];
        let onto = name_list(&request.destinations);
        let with_descendants = request.mode == RebaseMode::Stack;
        let count = selected.len();
        let (target, op_description) = if with_descendants {
            (
                MoveCommitsTarget::Roots(vec![commit.id().clone()]),
                format!("rebase commit {} and descendants", commit.id().hex()),
            )
        } else {
            let description = if count == 1 {
                format!("rebase commit {}", commit.id().hex())
            } else {
                format!("rebase {count} commits")
            };
            (MoveCommitsTarget::Commits(selected), description)
        };
        let mut tx = repo.start_transaction();
        let stats = pollster::block_on(move_commits(
            tx.repo_mut(),
            &MoveCommitsLocation {
                new_parent_ids: parents,
                new_child_ids: children,
                target,
            },
            &RebaseOptions::default(),
        ))
        .map_err(mutation_err)?;

        if stats.num_rebased_targets == 0 && stats.num_rebased_descendants == 0 {
            // Everything was already in place; like the CLI, record nothing.
            return Ok(MutationOutcome {
                operation_id: None,
                summary: if request.mode.inserts() {
                    format!(
                        "{change_id} is already {} {onto}",
                        request.mode.preposition()
                    )
                } else {
                    format!("{change_id} is already on {onto}")
                },
                target_change: Some(change_id.to_owned()),
            });
        }
        // The change follows its rewritten commit: for a divergent change
        // the node id is the commit id, which the rebase just replaced.
        let target_change = match stats.rebased_commits.get(commit.id()) {
            Some(jj_lib::rewrite::RebasedCommit::Rewritten(new_commit)) => Some(new_commit.clone()),
            _ => None,
        };
        let new_repo = finish_mutation(&mut workspace, &repo, tx, op_description)?;
        let target_change = match target_change {
            Some(new_commit) => display_id(new_repo.as_ref(), &new_commit),
            None => change_id.to_owned(),
        };

        let descendants = if with_descendants {
            stats.num_rebased_targets.saturating_sub(1)
        } else {
            stats.num_rebased_descendants
        };
        let summary = request.summary(descendants as usize, stats.num_rebased_targets > 0);
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: Some(target_change),
        })
    }

    fn create_bookmark(
        &self,
        path: &Path,
        name: &str,
        change_id: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let name = name.trim();
        validate_bookmark_name(name)?;
        if repo.view().get_local_bookmark(RefName::new(name)).is_present() {
            return Err(BackendError::MutationFailed(format!(
                "bookmark \u{201c}{name}\u{201d} already exists"
            )));
        }
        // No immutability gate: a bookmark is a ref, nothing is rewritten —
        // bookmarking trunk or another immutable change is legitimate.
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(name),
            RefTarget::normal(commit.id().clone()),
        );
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("create bookmark {name} pointing to commit {}", commit.id().hex()),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Created {name} on {change_id}"),
            target_change: Some(change_id.to_owned()),
        })
    }

    fn move_bookmark_at_operation(
        &self,
        path: &Path,
        name: &str,
        change_id: &str,
        operation_id: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        check_operation(&repo, operation_id, "bookmark")?;
        let name = name.trim();
        let target = repo.view().get_local_bookmark(RefName::new(name)).clone();
        if target.is_absent() {
            return Err(BackendError::BookmarkMissing(name.to_owned()));
        }
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        if target.as_normal() == Some(commit.id()) {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{name} already points at {change_id}"),
                target_change: Some(change_id.to_owned()),
            });
        }
        // The breadcrumb names the direction; a conflicted bookmark compares
        // against all its targets (and moving it resolves the conflict).
        let old_ids: Vec<CommitId> = target.present_adds().cloned().collect();
        let direction = if old_ids
            .iter()
            .all(|old| is_ancestor(repo.as_ref(), old, commit.id()))
        {
            ""
        } else if old_ids
            .iter()
            .all(|old| is_ancestor(repo.as_ref(), commit.id(), old))
        {
            " backwards"
        } else {
            " sideways"
        };
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(name),
            RefTarget::normal(commit.id().clone()),
        );
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("point bookmark {name} to commit {}", commit.id().hex()),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Moved {name}{direction} to {change_id}"),
            target_change: Some(change_id.to_owned()),
        })
    }

    fn rename_bookmark(
        &self,
        path: &Path,
        old_name: &str,
        new_name: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let old_name = old_name.trim();
        let new_name = new_name.trim();
        validate_bookmark_name(new_name)?;
        let target = repo
            .view()
            .get_local_bookmark(RefName::new(old_name))
            .clone();
        if target.is_absent() {
            return Err(BackendError::BookmarkMissing(old_name.to_owned()));
        }
        let target_change = target
            .present_adds()
            .next()
            .map(|id| display_id_of(repo.as_ref(), id))
            .transpose()?;
        if new_name == old_name {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{old_name} is already the name"),
                target_change,
            });
        }
        if repo
            .view()
            .get_local_bookmark(RefName::new(new_name))
            .is_present()
        {
            return Err(BackendError::MutationFailed(format!(
                "bookmark \u{201c}{new_name}\u{201d} already exists"
            )));
        }
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(new_name), target);
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new(old_name), RefTarget::absent());
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("rename bookmark {old_name} to {new_name}"),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Renamed {old_name} to {new_name}"),
            target_change,
        })
    }

    fn delete_bookmark(&self, path: &Path, name: &str) -> Result<MutationOutcome, BackendError> {
        self.delete_bookmark_if(path, name, None)
    }

    fn delete_bookmark_at(
        &self,
        path: &Path,
        name: &str,
        commit: &str,
    ) -> Result<MutationOutcome, BackendError> {
        self.delete_bookmark_if(path, name, Some(commit))
    }

    fn track_bookmark(
        &self,
        path: &Path,
        name: &str,
        remote: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let (name, remote) = (name.trim(), remote.trim());
        let symbol = validated_remote_symbol(repo.as_ref(), name, remote)?;
        let remote_ref = repo.view().get_remote_bookmark(symbol);
        if remote_ref.state == RemoteRefState::Tracked {
            return Err(BackendError::MutationFailed(format!(
                "{name}@{remote} is already tracked"
            )));
        }
        let target_change = remote_ref
            .target
            .present_adds()
            .next()
            .map(|id| display_id_of(repo.as_ref(), id))
            .transpose()?;
        let mut tx = repo.start_transaction();
        pollster::block_on(tx.repo_mut().track_remote_bookmark(symbol))
            .map_err(mutation_err)?;
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("track remote bookmark {name}@{remote}"),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Tracking {name}@{remote}"),
            target_change,
        })
    }

    fn untrack_bookmark(
        &self,
        path: &Path,
        name: &str,
        remote: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let (name, remote) = (name.trim(), remote.trim());
        let symbol = validated_remote_symbol(repo.as_ref(), name, remote)?;
        if repo.view().get_remote_bookmark(symbol).state != RemoteRefState::Tracked {
            return Err(BackendError::MutationFailed(format!(
                "{name}@{remote} is not tracked"
            )));
        }
        let mut tx = repo.start_transaction();
        tx.repo_mut().untrack_remote_bookmark(symbol);
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("untrack remote bookmark {name}@{remote}"),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Stopped tracking {name}@{remote}"),
            target_change: None,
        })
    }

    fn take_over_branch(
        &self,
        path: &Path,
        request: &TakeOverRequest<'_>,
    ) -> Result<MutationOutcome, BackendError> {
        self.take_over_branch_impl(path, request)
    }

    fn give_back_branch(
        &self,
        path: &Path,
        name: &str,
        remote: &str,
        number: u64,
    ) -> Result<MutationOutcome, BackendError> {
        self.give_back_branch_impl(path, name, remote, number)
    }

    fn delete_remote_bookmark(
        &self,
        path: &Path,
        name: &str,
        remote: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let (name, remote) = (name.trim(), remote.trim());
        let symbol = validated_remote_symbol(repo.as_ref(), name, remote)?;
        let tracked =
            repo.view().get_remote_bookmark(symbol).state == RemoteRefState::Tracked;
        let local_present = repo
            .view()
            .get_local_bookmark(RefName::new(name))
            .is_present();

        // The CLI dance as one action: an untracked branch tracks first
        // (deletions only propagate through tracked refs), the local
        // bookmark goes away, and the push carries the deletion out. The
        // prep records one operation; a tracked bookmark whose local is
        // already deleted skips straight to the push.
        if !tracked || local_present {
            let mut tx = repo.start_transaction();
            if !tracked {
                pollster::block_on(tx.repo_mut().track_remote_bookmark(symbol))
                    .map_err(mutation_err)?;
            }
            tx.repo_mut()
                .set_local_bookmark_target(RefName::new(name), RefTarget::absent());
            finish_mutation(
                &mut workspace,
                &repo,
                tx,
                format!("delete bookmark {name}"),
            )?;
        }
        // The push takes the write lock itself and reloads at the head.
        drop(write);
        self.push_bookmarks(path, &[name.to_owned()], Some(remote))
    }

    fn push_bookmarks(
        &self,
        path: &Path,
        names: &[String],
        remote: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        if names.is_empty() {
            return Err(BackendError::MutationFailed(
                "there are no bookmarks to push".to_owned(),
            ));
        }
        let remote_name = match remote {
            Some(name) => name.trim().to_owned(),
            None => {
                let all = git::get_all_remote_names(repo.store()).map_err(mutation_err)?;
                let expr = default_remotes(workspace.settings(), "git.push", &all)?;
                let matcher = expr.to_matcher();
                let mut matching: Vec<String> = all.iter().map(|r| r.as_str().to_owned()).collect();
                matching.retain(|name| matcher.is_match(name));
                // `jj git push` pushes to every remote `git.push` names; a
                // push here goes to one remote, so several are refused.
                if matching.len() > 1 {
                    return Err(BackendError::MutationFailed(format!(
                        "git.push names {}; Jiji pushes to one remote at a time",
                        name_list(&matching)
                    )));
                }
                // None matches: the check below refuses the name it gave.
                let named = || expr.exact_strings().next().unwrap_or_default().to_owned();
                matching.pop().unwrap_or_else(named)
            }
        };
        if RemoteName::new(&remote_name) == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
            return Err(BackendError::MutationFailed(
                "the \u{201c}git\u{201d} remote is jj's internal name for the backing \
                 git repository and cannot be pushed to"
                    .to_owned(),
            ));
        }
        if !git_remotes(repo.store()).iter().any(|r| r.name == remote_name) {
            return Err(BackendError::MutationFailed(format!(
                "there is no git remote named \u{201c}{remote_name}\u{201d}"
            )));
        }
        let remote_ref_name = RemoteName::new(&remote_name);

        // Classify every requested bookmark against its tracked remote
        // counterpart — jj-lib's own push classification, the same rules
        // `jj git push` applies.
        let view = repo.view();
        let mut updates: Vec<(&str, MergeDiff<Option<CommitId>>)> = Vec::new();
        let mut seen: HashSet<&str> = HashSet::new();
        for raw in names {
            let name = raw.trim();
            if name.is_empty() || !seen.insert(name) {
                continue;
            }
            let ref_name = RefName::new(name);
            let local_target = view.get_local_bookmark(ref_name);
            let remote_ref = view.get_remote_bookmark(RemoteRefSymbol {
                name: ref_name,
                remote: remote_ref_name,
            });
            // Curated deviation: a name with no local bookmark and no
            // tracked remote counterpart has nothing to push or delete. The
            // CLI warns "No matching bookmarks" and exits cleanly; from an
            // explicit UI action that is a stale plan, so it refuses.
            if local_target.is_absent() && remote_ref.tracked_target().is_absent() {
                return Err(BackendError::BookmarkMissing(name.to_owned()));
            }
            match classify_ref_push_action(LocalAndRemoteRef {
                local_target,
                remote_ref,
            }) {
                RefPushAction::AlreadyMatches => {}
                RefPushAction::LocalConflicted => {
                    return Err(BackendError::MutationFailed(format!(
                        "Bookmark \u{201c}{name}\u{201d} is conflicted; repoint it \
                         before pushing"
                    )));
                }
                RefPushAction::RemoteConflicted => {
                    return Err(BackendError::MutationFailed(format!(
                        "Bookmark \u{201c}{name}@{remote_name}\u{201d} is conflicted; \
                         fetch to update it first"
                    )));
                }
                RefPushAction::RemoteUntracked => {
                    return Err(BackendError::MutationFailed(format!(
                        "A non-tracking remote bookmark \u{201c}{name}@{remote_name}\u{201d} \
                         already exists; track it first (jj bookmark track \
                         {name} --remote={remote_name})"
                    )));
                }
                RefPushAction::Update(update) => updates.push((name, update)),
            }
        }
        if updates.is_empty() {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("Everything is already pushed to {remote_name}"),
                target_change: None,
            });
        }

        // CLI parity: every commit that would land on the remote — the
        // range from the remote's current positions up to the pushed
        // targets — must be presentable before anything runs.
        check_commits_ready_to_push(&workspace, repo.as_ref(), remote_ref_name, &updates)?;

        let op_description = match &updates[..] {
            [(name, _)] => format!("push bookmark {name} to git remote {remote_name}"),
            _ => format!(
                "push bookmarks {} to git remote {remote_name}",
                updates.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(", ")
            ),
        };

        let subprocess_options = git::GitSubprocessOptions::from_settings(workspace.settings())
            .map_err(|err| BackendError::ConfigInvalid(format!("git.executable-path: {err}")))?;
        let targets = git::GitPushRefTargets {
            bookmarks: updates
                .iter()
                .map(|(name, update)| (RefName::new(name).to_owned(), update.clone()))
                .collect(),
            tags: Vec::new(),
        };
        let mut tx = repo.start_transaction();
        let stats = git::push_refs(
            tx.repo_mut(),
            subprocess_options,
            remote_ref_name,
            &targets,
            &mut QuietGitCallback,
            &git::GitPushOptions::default(),
        )
        .map_err(|err| {
            BackendError::MutationFailed(format!("could not push to {remote_name}: {err}"))
        })?;

        // Two kinds of refusal. Force-with-lease: the remote moved past
        // what the last fetch recorded. And the remote's own: a rule or a
        // hook there turned the push down, with the branch where the
        // last fetch saw it. They are told apart, because what to do is
        // not the same: fetching again helps only with the first.
        // Nothing pushed → record nothing, like the CLI; a partial push
        // keeps its operation (the remote really moved) and the error
        // tells the rest of the story.
        let moved: Vec<String> = stats
            .rejected
            .iter()
            .map(|(ref_name, _)| bookmark_of_git_ref(ref_name.as_str()))
            .collect();
        let turned_down: Vec<(String, Option<String>)> = stats
            .remote_rejected
            .iter()
            .map(|(ref_name, reason)| (bookmark_of_git_ref(ref_name.as_str()), reason.clone()))
            .collect();
        let refused = !moved.is_empty() || !turned_down.is_empty();
        if refused && stats.pushed.is_empty() {
            return Err(push_refused_error(&moved, &turned_down, &remote_name, None));
        }
        let new_repo = finish_mutation(&mut workspace, &repo, tx, op_description)?;
        // A branch this push deleted is no longer one that was taken over.
        taken::forget_gone(&workspace, new_repo.view());
        if refused {
            let pushed: Vec<String> = stats
                .pushed
                .iter()
                .map(|ref_name| bookmark_of_git_ref(ref_name.as_str()))
                .collect();
            return Err(push_refused_error(&moved, &turned_down, &remote_name, Some(&pushed)));
        }

        let (pushed, deleted): (Vec<&str>, Vec<&str>) = {
            let mut pushed = Vec::new();
            let mut deleted = Vec::new();
            for (name, update) in &updates {
                if update.after.is_some() {
                    pushed.push(*name);
                } else {
                    deleted.push(*name);
                }
            }
            (pushed, deleted)
        };
        let summary = match (&pushed[..], &deleted[..]) {
            ([name], []) => format!("Pushed {name} to {remote_name}"),
            (names, []) => format!("Pushed {} bookmarks to {remote_name}", names.len()),
            ([], [name]) => format!("Deleted {name} on {remote_name}"),
            ([], names) => format!("Deleted {} bookmarks on {remote_name}", names.len()),
            (names, gone) => format!(
                "Pushed {} bookmark{} and deleted {} on {remote_name}",
                names.len(),
                if names.len() == 1 { "" } else { "s" },
                gone.len()
            ),
        };
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: None,
        })
    }

    fn git_fetch(
        &self,
        path: &Path,
        remotes: Option<&[String]>,
    ) -> Result<MutationOutcome, BackendError> {
        self.fetch_from(path, remotes, None)
    }

    fn git_fetch_branch(
        &self,
        path: &Path,
        remote: &str,
        branch: &str,
    ) -> Result<MutationOutcome, BackendError> {
        self.fetch_from(path, Some(&[remote.to_owned()]), Some(branch.trim()))
    }

    fn fetch_pr_head(
        &self,
        path: &Path,
        remote: &str,
        number: u64,
        bookmark: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let settings = workspace.settings().clone();

        let name = bookmark.trim();
        validate_bookmark_name(name)?;
        if repo.view().get_local_bookmark(RefName::new(name)).is_present() {
            return Err(BackendError::MutationFailed(format!(
                "bookmark \u{201c}{name}\u{201d} already exists"
            )));
        }
        let remote = remote.trim();
        let all_remotes = git::get_all_remote_names(repo.store()).map_err(|err| {
            BackendError::MutationFailed(format!("could not list git remotes: {err}"))
        })?;
        if !all_remotes.iter().any(|r| r.as_str() == remote) {
            return Err(BackendError::MutationFailed(format!(
                "there is no git remote named \u{201c}{remote}\u{201d}"
            )));
        }

        // The raw fetch. jj-lib's fetch engine only expands branch and tag
        // refspecs, and jj has no way to fetch `refs/pull/*` at all
        // (jj-vcs/jj#4388) — so run git the way jj's own subprocess layer
        // does (same executable setting, same git dir) into a temporary
        // ref jj's importer never reads, then hand the arrived commit to
        // jj-lib. `--no-write-fetch-head` keeps the fetch invisible to
        // other git tooling, like jj's own fetches.
        let subprocess_options = git::GitSubprocessOptions::from_settings(&settings)
            .map_err(|err| BackendError::ConfigInvalid(format!("git.executable-path: {err}")))?;
        let git_dir = git::get_git_backend(repo.store())
            .map_err(mutation_err)?
            .git_repo_path()
            .to_owned();
        let pr_ref = format!("refs/pull/{number}/head");
        let temp_ref = format!("refs/jiji/pr-{number}-head");
        run_git(
            &subprocess_options,
            &git_dir,
            &[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--",
                remote,
                &format!("+{pr_ref}:{temp_ref}"),
            ],
        )
        .map_err(|stderr| {
            if stderr.contains("couldn't find remote ref") {
                BackendError::MutationFailed(format!(
                    "{remote} has no pull request #{number} (it serves no {pr_ref})"
                ))
            } else {
                BackendError::MutationFailed(format!(
                    "could not fetch {pr_ref} from {remote}: {stderr}"
                ))
            }
        })?;
        let oid = run_git(&subprocess_options, &git_dir, &["rev-parse", "--verify", &temp_ref])
            .map_err(|stderr| {
                BackendError::MutationFailed(format!(
                    "the fetched PR ref did not arrive: {stderr}"
                ))
            })?;
        // Best-effort cleanup; a leftover temp ref is invisible to jj.
        let _ = run_git(&subprocess_options, &git_dir, &["update-ref", "-d", &temp_ref]);
        let commit_id = CommitId::try_from_hex(oid.trim()).ok_or_else(|| {
            BackendError::MutationFailed(format!(
                "git answered a malformed commit id for {pr_ref}: {oid}"
            ))
        })?;
        let commit = repo.store().get_commit(&commit_id).map_err(mutation_err)?;

        let mut tx = repo.start_transaction();
        pollster::block_on(tx.repo_mut().add_head(&commit)).map_err(mutation_err)?;
        tx.repo_mut().set_local_bookmark_target(
            RefName::new(name),
            RefTarget::normal(commit_id.clone()),
        );
        // No CLI command exists for this, so the op description is Jiji's
        // own — kept in jj's lowercase op-log voice.
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("fetch pull request #{number} into bookmark {name}"),
        )?;
        let target = display_id_of(new_repo.as_ref(), &commit_id)?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Fetched PR #{number} into {name}"),
            target_change: Some(target),
        })
    }

    fn trunk_text_file(
        &self,
        path: &Path,
        candidates: &[String],
    ) -> Result<Option<(String, String)>, BackendError> {
        let (workspace, repo) = self.load_repo_at_head(path)?;
        let Some(trunk) = resolve_trunk(&workspace, repo.as_ref())? else {
            return Ok(None);
        };
        let commit = repo.store().get_commit(&trunk.target).map_err(snapshot_err)?;
        let tree = commit.tree();
        for candidate in candidates {
            let Ok(repo_path) = RepoPath::from_internal_string(candidate) else {
                continue;
            };
            // Only a plain, non-conflicted file answers; anything else
            // (missing, conflicted, a symlink) skips to the next candidate.
            let value = pollster::block_on(tree.path_value(repo_path)).map_err(snapshot_err)?;
            let materialized = pollster::block_on(jj_lib::conflicts::materialize_tree_value(
                repo.store(),
                repo_path,
                value,
                tree.labels(),
            ))
            .map_err(snapshot_err)?;
            let MaterializedTreeValue::File(mut file) = materialized else {
                continue;
            };
            let bytes =
                pollster::block_on(file.read_all(repo_path)).map_err(snapshot_err)?;
            if bytes.len() as u64 > MAX_TRUNK_TEXT_FILE_BYTES {
                continue;
            }
            match String::from_utf8(bytes) {
                Ok(text) => return Ok(Some((candidate.clone(), text))),
                Err(_) => continue,
            }
        }
        Ok(None)
    }

    fn landed_check(
        &self,
        path: &Path,
        remote: &str,
        trunk: &str,
        landing: &str,
        head: &str,
        bottom: &str,
        top: &str,
    ) -> Result<LandedCheck, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        let trunk = landing_trunk(repo.as_ref(), remote, trunk)
            .map_err(BackendError::SnapshotFailed)?;
        let bottom = resolve_change_commit(&repo, bottom)?;
        let top = resolve_change_commit(&repo, top)?;
        // The run's diff starts at the commit below it in the stack, which
        // the stack walk reaches through first parents. A merge of all of
        // `bottom`'s parents would already contain whatever a side branch
        // brings in, and the diff would come out without it.
        let below = bottom.parent_ids().first().ok_or_else(|| {
            BackendError::MutationFailed("the root commit is not part of any stack".to_owned())
        })?;
        let base_tree = repo.store().get_commit(below).map_err(snapshot_err)?.tree();
        let top_tree = top.tree();
        // What applying the run's whole diff on top of `onto` would still
        // change: the paths where the tree a rebase of the run onto it
        // ends with differs from `onto` itself. Nothing means `onto` holds
        // the run.
        let lacking = |onto: &Commit,
                       base_tree: &MergedTree|
         -> Result<(Vec<String>, u32), BackendError> {
            let onto_tree = onto.tree();
            let reapplied = reapply(&onto_tree, base_tree, &top_tree)?;
            Ok(differing_paths(&onto_tree, &reapplied))
        };
        let tip = repo.store().get_commit(&trunk).map_err(snapshot_err)?;

        // The commits themselves are part of trunk's history (a merge
        // commit, or a branch trunk was moved onto). That alone proves
        // nothing: a merge can take a branch in and keep none of its
        // content (seen on GitHub, which then names that merge as the pull
        // request's). So the commit where they entered trunk's line is
        // asked, whatever commit the forge names. A later revert does not
        // count against them; content dropped at that merge does.
        if is_ancestor(repo.as_ref(), top.id(), &trunk) {
            let entry = entry_into(repo.as_ref(), top.id(), &tip)?;
            // And that commit is asked about everything it brought in,
            // not about the span the caller happens to know. A caller
            // that has only the pull request's head (a landed bookmark
            // found again, with nothing mutable left to walk) names one
            // commit; the merge brought in the whole branch, and it can
            // keep the last commit's change and drop an earlier one's.
            // A history where trunk and the branch merged each other
            // before has more than one such place. Then each of them is
            // asked about, and the span the caller named as well (it is
            // what was asked before there was more than one answer, and
            // nothing that was kept on its account is deleted now). One
            // tree has to hold them all: the commit where the branch came
            // in, or else trunk's tip. A branch part of which is at the
            // one and part at the other never was on trunk whole, and its
            // bookmark stays.
            let left_at = branch_points(repo.as_ref(), &entry, top.id())?;
            let mut spans: Vec<MergedTree> = left_at.iter().map(Commit::tree).collect();
            if spans.len() != 1 {
                spans.push(base_tree.clone());
            }
            let mut missing: Option<(Vec<String>, u32)> = None;
            for span_base in &spans {
                let (paths, more) = lacking(&entry, span_base)?;
                if !paths.is_empty() {
                    missing.get_or_insert((paths, more));
                }
            }
            let Some((paths, more)) = missing else {
                return Ok(LandedCheck::Landed);
            };
            for span_base in &spans {
                if !lacking(&tip, span_base)?.0.is_empty() {
                    return Ok(LandedCheck::Missing { paths, more });
                }
            }
            return Ok(LandedCheck::Held);
        }

        let Some(landing_id) = resolve_commit_id(&repo, landing)? else {
            return Ok(LandedCheck::Unfetched);
        };
        let on_trunk = is_ancestor(repo.as_ref(), &landing_id, &trunk);
        // The pull request's merge speaks for these changes only if it
        // was merged from exactly these commits.
        let same_head = resolve_commit_id(&repo, head)?.is_some_and(|id| id == *top.id());
        if same_head && on_trunk {
            let landing = repo.store().get_commit(&landing_id).map_err(snapshot_err)?;
            let (paths, more) = lacking(&landing, &base_tree)?;
            if paths.is_empty() {
                return Ok(LandedCheck::Landed);
            }
            // The named commit lacks something. Trunk's tip may still
            // hold the changes: they can arrive by another road.
            if lacking(&tip, &base_tree)?.0.is_empty() {
                return Ok(LandedCheck::Held);
            }
            return Ok(LandedCheck::Missing { paths, more });
        }
        let (paths, more) = lacking(&tip, &base_tree)?;
        Ok(if paths.is_empty() {
            LandedCheck::Held
        } else if on_trunk {
            LandedCheck::Missing { paths, more }
        } else {
            LandedCheck::Elsewhere
        })
    }

    fn lands_as_tip(
        &self,
        path: &Path,
        remote: &str,
        trunk: &str,
        bottom: &str,
        first_top: &str,
        tip: &str,
    ) -> Result<TipCheck, BackendError> {
        let (_workspace, repo) = self.load_repo_at_head(path)?;
        let trunk = landing_trunk(repo.as_ref(), remote, trunk)
            .map_err(BackendError::SnapshotFailed)?;
        let bottom = resolve_change_commit(&repo, bottom)?;
        let first_top = resolve_change_commit(&repo, first_top)?;
        let tip = resolve_change_commit(&repo, tip)?;
        // The stack's own line, from the tip down to `bottom`. A merge on
        // it is rebased by other rules than a plain commit, and a line
        // that does not pass through the commits named is not the stack
        // the caller means: neither is judged.
        let mut line: Vec<Commit> = Vec::new();
        let mut at = tip;
        loop {
            let [parent] = at.parent_ids() else {
                return Ok(TipCheck::Unknown);
            };
            let parent = parent.clone();
            let reached = at.id() == bottom.id();
            line.push(at);
            if reached {
                break;
            }
            if line.len() >= MAX_TIP_CHECK_COMMITS {
                return Ok(TipCheck::Unknown);
            }
            at = repo.store().get_commit(&parent).map_err(snapshot_err)?;
        }
        line.reverse();
        let Some(first) = line.iter().position(|c| c.id() == first_top.id()) else {
            return Ok(TipCheck::Unknown);
        };
        let below = &bottom.parent_ids()[0];
        if *below == trunk {
            // Trunk has not moved under the stack: one pull request at a
            // time and the tip in one go are the same commits.
            return Ok(TipCheck::Same);
        }
        let trunk_tree = repo.store().get_commit(&trunk).map_err(snapshot_err)?.tree();
        let base_tree = repo.store().get_commit(below).map_err(snapshot_err)?.tree();
        if !is_ancestor(repo.as_ref(), below, &trunk) {
            // What the stack sits on is not part of trunk's history. It
            // can be on trunk all the same: a pull request that landed as
            // a squash leaves its own commits here until they are swept,
            // with the rest of the stack still on top of them. That is
            // judged too, when trunk holds everything those commits hold,
            // measured from where they left trunk's history. A stack on
            // anything else is not.
            let forks = pollster::block_on(
                repo.index()
                    .common_ancestors(std::slice::from_ref(below), std::slice::from_ref(&trunk)),
            )
            .map_err(snapshot_err)?;
            let [fork] = forks.as_slice() else {
                return Ok(TipCheck::Unknown);
            };
            let fork_tree = repo.store().get_commit(fork).map_err(snapshot_err)?.tree();
            let with_base = reapply(&trunk_tree, &fork_tree, &base_tree)?;
            if !differing_paths(&trunk_tree, &with_base).0.is_empty() {
                return Ok(TipCheck::Unknown);
            }
        }
        // The tip in one go: the stack's net change, merged into trunk.
        let whole = reapply(&trunk_tree, &base_tree, &line[line.len() - 1].tree())?;
        // One pull request at a time: the first in one piece, as the
        // forge merges it, then each commit above it in turn, as the
        // rebase that follows a landing replays them.
        let mut stepwise = reapply(&trunk_tree, &base_tree, &line[first].tree())?;
        for pair in line[first..].windows(2) {
            stepwise = reapply(&stepwise, &pair[0].tree(), &pair[1].tree())?;
        }
        let (paths, more) = differing_paths(&whole, &stepwise);
        Ok(if paths.is_empty() {
            TipCheck::Same
        } else {
            TipCheck::Differs { paths, more }
        })
    }

    fn revert_operation(&self, path: &Path, op_id: &str) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let bad_op = resolve_operation(&repo, op_id)?;
        let mut parents = pollster::block_on(bad_op.parents())
            .map_err(mutation_err)?
            .into_iter();
        let Some(parent_op) = parents.next() else {
            return Err(BackendError::MutationFailed(
                "the root operation cannot be reverted".into(),
            ));
        };
        if parents.next().is_some() {
            return Err(BackendError::MutationFailed(format!(
                "operation {op_id} merges concurrent operations and cannot be reverted on its own"
            )));
        }
        let label = op_label(&bad_op);

        // The CLI's `jj op revert`: three-way-merge the bad operation's
        // parent state into the current state using the bad state as base —
        // current + (parent − bad), i.e. just that operation backed out,
        // everything after it kept.
        let loader = repo.loader();
        let bad_repo = pollster::block_on(loader.load_at(&bad_op)).map_err(mutation_err)?;
        let parent_repo = pollster::block_on(loader.load_at(&parent_op)).map_err(mutation_err)?;
        let mut tx = repo.start_transaction();
        pollster::block_on(tx.repo_mut().merge(&bad_repo, &parent_repo)).map_err(mutation_err)?;
        // The merge records heads the bad operation added (duplicate,
        // revert) as abandoned commits instead of editing the view; settle
        // them now so the no-op comparison below sees the real resulting
        // state instead of answering "already undone".
        pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;
        let reverted_view =
            view_with_git_state_kept(tx.repo().view().store_view(), repo.view().store_view());
        // One curated deviation: when the inverse is already part of the
        // current state (the Undo button clicked twice), record nothing.
        // The CLI records a second revert operation here whose op diff is
        // empty — internal rewrite bookkeeping, not a state change
        // (verified against jj 0.41).
        if reverted_view == *repo.view().store_view() {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("{label} is already undone"),
                target_change: None,
            });
        }
        tx.repo_mut().set_view(reverted_view);
        let new_repo = finish_workspace_change(
            &mut workspace,
            &repo,
            tx,
            format!("revert operation {}", bad_op.id().hex()),
            Some(parent_repo.view()),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Reverted {label}"),
            target_change: working_copy_change(&workspace, &new_repo)?,
        })
    }

    fn restore_operation(
        &self,
        path: &Path,
        op_id: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let target_op = resolve_operation(&repo, op_id)?;
        let label = op_label(&target_op);

        // The CLI's `jj op restore`: the target operation's view becomes the
        // current view wholesale, unwinding everything after it.
        let target_view = pollster::block_on(target_op.view()).map_err(mutation_err)?;
        let restored_view =
            view_with_git_state_kept(target_view.store_view(), repo.view().store_view());
        if restored_view == *repo.view().store_view() {
            // Restoring to where the repo already stands; like the CLI's
            // "Nothing changed.", record nothing.
            return Ok(MutationOutcome {
                operation_id: None,
                summary: "The repo is already in this state".into(),
                target_change: None,
            });
        }
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_view(restored_view);
        let new_repo = finish_workspace_change(
            &mut workspace,
            &repo,
            tx,
            format!("restore to operation {}", target_op.id().hex()),
            Some(&target_view),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Restored to {label}"),
            target_change: working_copy_change(&workspace, &new_repo)?,
        })
    }

    fn undo(&self, path: &Path) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        // The CLI's `jj undo`. After an undo, the operation it went back
        // to is the one undone, so each undo steps further back; and an
        // undo never goes back to an undo, only to where that one went.
        let current = repo.operation().clone();
        let target = restored_by(&repo, &current, &[UNDO_PREFIX])?.unwrap_or(current);
        refuse_other_workspace(&workspace, &target, "undo")?;
        let mut parents = pollster::block_on(target.parents())
            .map_err(mutation_err)?
            .into_iter();
        let Some(parent) = parents.next() else {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: "Nothing to undo".into(),
                target_change: None,
            });
        };
        if parents.next().is_some() {
            return Err(BackendError::MutationFailed(format!(
                "operation {} merges concurrent operations and cannot be undone; restore \
                 an earlier operation instead",
                short_operation_id(target.id())
            )));
        }
        let parent = restored_by(&repo, &parent, &[UNDO_PREFIX])?.unwrap_or(parent);
        let summary = format!("Undid {}", stack_label(&repo, target));
        restore_for_stack(&mut workspace, &repo, &parent, UNDO_PREFIX, summary)
    }

    fn redo(&self, path: &Path) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        // The CLI's `jj redo`, its stack kept like the undo stack: only an
        // undo can be redone, by going back to the state it was made in.
        let current = repo.operation().clone();
        let target = restored_by(&repo, &current, &[REDO_PREFIX])?.unwrap_or(current);
        if !target.metadata().description.starts_with(UNDO_PREFIX) {
            return Ok(MutationOutcome {
                operation_id: None,
                summary: "Nothing to redo".into(),
                target_change: None,
            });
        }
        refuse_other_workspace(&workspace, &target, "redo")?;
        let parents = pollster::block_on(target.parents()).map_err(mutation_err)?;
        let Ok([parent]) = <[Operation; 1]>::try_from(parents) else {
            return Err(mutation_err("an undo operation has more than one parent"));
        };
        let parent = restored_by(&repo, &parent, &[REDO_PREFIX])?.unwrap_or(parent);
        let summary = format!("Redid {}", stack_label(&repo, parent.clone()));
        restore_for_stack(&mut workspace, &repo, &parent, REDO_PREFIX, summary)
    }

    fn resolve_conflict(
        &self,
        path: &Path,
        change_id: &str,
        file_path: &str,
    ) -> Result<MutationOutcome, BackendError> {
        // Phase 1 — materialize the conflict, exactly like `jj resolve`
        // starting up: sync, resolve the change, refuse immutable targets,
        // and extract the conflict's sides.
        let (write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;
        let tool = crate::merge_tool::resolve_merge_tool(workspace.settings())?;

        let tree = commit.tree();
        let conflict = conflicts::Conflict::read(repo.store(), &tree, change_id, file_path)?;
        conflict.two_sides()?;
        let repo_path = conflict.path;
        let file = &conflict.file;

        // Marker length and the pre-populated output, mirroring the CLI:
        // markers only for tools that edit them in place; the tool's marker
        // style overrides `ui.conflict-marker-style`.
        let uses_marker_length = tool.merge_args.iter().any(|arg| arg.contains("$marker_length"));
        let marker_len = if tool.edits_conflict_markers || uses_marker_length {
            choose_materialized_conflict_marker_len(&file.contents)
        } else {
            MIN_CONFLICT_MARKER_LEN
        };
        let initial_output = if tool.edits_conflict_markers {
            let style = match tool.marker_style {
                Some(style) => style,
                None => workspace
                    .settings()
                    .get::<ConflictMarkerStyle>("ui.conflict-marker-style")
                    .map_err(|err| {
                        BackendError::ConfigInvalid(format!("ui.conflict-marker-style: {err}"))
                    })?,
            };
            let options = ConflictMaterializeOptions {
                marker_style: style,
                marker_len: Some(marker_len),
                merge: repo.store().merge_options().clone(),
            };
            materialize_merge_result_to_bytes(&file.contents, &file.labels, &options).into()
        } else {
            Vec::new()
        };

        // Phase 2 — hand off to the tool and wait. No transaction is open
        // and the write lock is released; the merge window can stay up for
        // as long as the user needs while refreshes and other actions run.
        drop(write);
        let file_name = repo_path
            .components()
            .next_back()
            .map(|name| name.as_internal_str().to_owned())
            .unwrap_or_default();
        let output = crate::merge_tool::run_merge_tool(
            &tool,
            &crate::merge_tool::MergeInput {
                base: file.contents.get_remove(0).map(|c| c.as_slice()).unwrap_or_default(),
                left: file.contents.get_add(0).map(|c| c.as_slice()).unwrap_or_default(),
                right: file.contents.get_add(1).map(|c| c.as_slice()).unwrap_or_default(),
                initial_output: &initial_output,
                file_name: &file_name,
                repo_path: file_path,
                marker_len,
            },
        )?;

        // Phase 3 — record the result. The repo may have moved while the
        // merge window was open (the CLI blindly rewrites; Jiji re-reads):
        // reload at the current head, follow the change id to its current
        // commit, and refuse if the file itself changed underneath the tool.
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id).map_err(|err| match err {
            BackendError::ChangeMissing(id) => BackendError::MutationFailed(format!(
                "{id} disappeared while the merge tool was open; nothing was recorded"
            )),
            err => err,
        })?;
        check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;
        let tree = commit.tree();
        let current_value = pollster::block_on(tree.path_value(repo_path)).map_err(snapshot_err)?;
        if current_value != conflict.value {
            return Err(BackendError::MutationFailed(format!(
                "{file_path} in {change_id} changed while the merge tool was open; \
                 nothing was recorded — resolve it again"
            )));
        }

        let store = repo.store().clone();
        let new_file_ids = if tool.edits_conflict_markers || output.exit_implies_conflict {
            // Remaining conflict markers parse back into a (possibly
            // partially resolved) conflict.
            pollster::block_on(update_from_content(
                &file.unsimplified_ids,
                &store,
                repo_path,
                &output.content,
                marker_len,
            ))
            .map_err(mutation_err)?
        } else {
            let file_id =
                pollster::block_on(store.write_file(repo_path, &mut output.content.as_slice()))
                    .map_err(mutation_err)?;
            Merge::normal(file_id)
        };
        // An exit code that promised conflict markers, but none parsed:
        // most likely broken markers — treating it as resolved would lie.
        if output.exit_implies_conflict && new_file_ids.is_resolved() {
            return Err(BackendError::MutationFailed(format!(
                "\u{201c}{}\u{201d} reported unresolved conflicts but left no valid conflict \
                 markers in {file_path}; nothing was recorded",
                tool.name
            )));
        }
        conflict.record(&mut workspace, &repo, &commit, change_id, new_file_ids, "")
    }

    fn resolve_conflict_take(
        &self,
        path: &Path,
        change_id: &str,
        file_path: &str,
        side: ConflictSide,
    ) -> Result<MutationOutcome, BackendError> {
        let (index, suffix) = match side {
            ConflictSide::Ours => (0, " by taking ours"),
            ConflictSide::Theirs => (1, " by taking theirs"),
        };
        self.resolve_with(path, change_id, file_path, suffix, |conflict, _| {
            conflict.two_sides()?;
            Ok(Merge::resolved(
                conflict.file.ids.get_add(index).unwrap().clone(),
            ))
        })
    }

    fn resolve_regions(
        &self,
        path: &Path,
        change_id: &str,
        file_path: &str,
        revision: &str,
        choices: &[Option<RegionChoice>],
    ) -> Result<MutationOutcome, BackendError> {
        self.resolve_with(path, change_id, file_path, "", |conflict, store| {
            conflict.apply(store, revision, choices)
        })
    }

    fn update_stale_workspace(&self, path: &Path) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let ws_name = workspace.workspace_name().to_owned();
        let wc_op_id = workspace.working_copy().operation_id().clone();

        let wc_op = match pollster::block_on(repo.loader().load_operation(&wc_op_id)) {
            Ok(op) => op,
            Err(OpStoreError::ObjectNotFound { .. }) => {
                // The operation the working copy was last updated at is gone
                // (GC'd op store): nothing to replay the disk state against.
                // Like the CLI, park a recovery commit on the workspace's
                // recorded position — its tree, so the next snapshot records
                // whatever is on disk as changes *in that commit* instead of
                // guessing parents.
                let mut locked_ws =
                    pollster::block_on(workspace.start_working_copy_mutation()).map_err(mutation_err)?;
                let (new_repo, new_commit) = pollster::block_on(
                    jj_lib::workspace::create_and_check_out_recovery_commit(
                        locked_ws.locked_wc(),
                        &repo,
                        ws_name,
                        RECOVERY_COMMIT_DESCRIPTION,
                    ),
                )
                .map_err(mutation_err)?;
                pollster::block_on(locked_ws.finish(new_repo.op_id().clone())).map_err(mutation_err)?;
                let synced = sync_workspace(&mut workspace, new_repo.clone())?;
                return Ok(MutationOutcome {
                    operation_id: Some(short_operation_id(new_repo.op_id())),
                    summary: format!(
                        "Recovered the workspace: its files were saved into new commit {}",
                        display_id(synced.as_ref(), &new_commit)
                    ),
                    target_change: Some(display_id(synced.as_ref(), &new_commit)),
                });
            }
            Err(err) => return Err(mutation_err(err)),
        };

        // Record what is on disk on top of the working copy's *own*
        // operation first, exactly like the CLI: unsaved edits belong to the
        // stale working-copy commit, not to whatever the repo moved to.
        // Reloading at head afterwards merges that operation branch in (the
        // fresh working-copy position wins the view merge).
        let stale_repo =
            pollster::block_on(workspace.repo_loader().load_at(&wc_op)).map_err(mutation_err)?;
        let stale_repo = snapshot_working_copy(&mut workspace, stale_repo)?;
        let stale_wc_commit = stale_repo
            .view()
            .get_wc_commit_id(&ws_name)
            .map(|id| stale_repo.store().get_commit(id))
            .transpose()
            .map_err(mutation_err)?;
        let repo = pollster::block_on(workspace.load_at_head()).map_err(mutation_err)?;
        let Some(desired_id) = repo.view().get_wc_commit_id(&ws_name).cloned() else {
            return Err(BackendError::MutationFailed(
                "this workspace is no longer listed in the repo".into(),
            ));
        };
        let desired = repo.store().get_commit(&desired_id).map_err(mutation_err)?;

        let mut locked_ws = pollster::block_on(workspace.start_working_copy_mutation()).map_err(mutation_err)?;
        match pollster::block_on(WorkingCopyFreshness::check_stale(
            locked_ws.locked_wc(),
            &desired,
            &repo,
        ))
        .map_err(mutation_err)?
        {
            WorkingCopyFreshness::Fresh | WorkingCopyFreshness::Updated(_) => {
                drop(locked_ws);
                Ok(MutationOutcome {
                    operation_id: None,
                    summary: "The workspace is not stale".to_owned(),
                    target_change: Some(display_id(repo.as_ref(), &desired)),
                })
            }
            WorkingCopyFreshness::WorkingCopyStale | WorkingCopyFreshness::SiblingOperation => {
                // The same guard the CLI applies: the on-disk state must
                // still be the one the snapshot above recorded.
                let stale_tree_ids = stale_wc_commit.as_ref().map(|commit| commit.tree_ids());
                if stale_tree_ids != Some(locked_ws.locked_wc().old_tree().tree_ids()) {
                    return Err(BackendError::MutationFailed(
                        "another client moved the working copy while it was being \
                         recovered; try again"
                            .into(),
                    ));
                }
                pollster::block_on(locked_ws.locked_wc().check_out(&desired))
                    .map_err(mutation_err)?;
                pollster::block_on(locked_ws.finish(repo.op_id().clone())).map_err(mutation_err)?;
                // Now unstale: finish like the start of any command (git
                // imports + snapshot), exactly what the CLI does after
                // recovery.
                let synced = sync_workspace(&mut workspace, repo)?;
                Ok(MutationOutcome {
                    // The checkout records no operation of its own — jj's
                    // model too ('jj workspace update-stale' only records
                    // the working-copy snapshot, and there is nothing an
                    // Undo could meaningfully revert).
                    operation_id: None,
                    summary: format!(
                        "Updated the workspace to {}",
                        display_id(synced.as_ref(), &desired)
                    ),
                    target_change: Some(display_id(synced.as_ref(), &desired)),
                })
            }
        }
    }

    fn add_workspace(
        &self,
        path: &Path,
        name: &str,
        destination: &Path,
        revision: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        if name.is_empty() {
            return Err(mutation_err("the new workspace needs a name"));
        }
        let new_name = WorkspaceName::new(name);
        if repo.view().get_wc_commit_id(new_name).is_some() {
            return Err(mutation_err(format!(
                "there is already a workspace named \u{201c}{name}\u{201d}"
            )));
        }
        // Resolved before anything is made, as the CLI does, so that a
        // revset that fails leaves no half-made workspace behind.
        let parents: Vec<Commit> = match revision {
            Some(change_id) => vec![resolve_change_commit_for_mutation(&repo, change_id)?],
            None => {
                let refused = |err: String| {
                    BackendError::RevsetInvalid(format!("revsets.workspace-add: {err}"))
                };
                let text = workspace
                    .settings()
                    .get_string("revsets.workspace-add")
                    .map_err(|err| refused(err.to_string()))?;
                let expr =
                    resolve_revset_text(&workspace, repo.as_ref(), &text).map_err(refused)?;
                let ids: Vec<CommitId> = all_revisions(expr, repo.as_ref())?;
                if ids.is_empty() {
                    return Err(refused("it names no revision".to_owned()));
                }
                ids.iter()
                    .map(|id| repo.store().get_commit(id).map_err(snapshot_err))
                    .collect::<Result<_, _>>()?
            }
        };
        // Read only where Git shares the working copy, as in the CLI, and
        // before the folder is made, so that a bad value leaves none.
        let settings = workspace.settings();
        let colocate = is_colocated(&workspace, repo.store())
            && (settings.get_bool("git.colocate"))
                .map_err(|err| BackendError::ConfigInvalid(format!("git.colocate: {err}")))?;
        if !destination.exists() {
            std::fs::create_dir(destination).map_err(|err| {
                mutation_err(format!("could not make {}: {err}", destination.display()))
            })?;
        } else if !jj_lib::file_util::is_empty_dir(destination).map_err(mutation_err)? {
            return Err(mutation_err(format!(
                "{} exists and is not an empty folder",
                destination.display()
            )));
        }
        if colocate {
            let options = git::GitSubprocessOptions::from_settings(settings).map_err(|err| {
                BackendError::ConfigInvalid(format!("git.executable-path: {err}"))
            })?;
            git::create_worktree(repo.store(), options, destination).map_err(mutation_err)?;
        }
        // Records "add workspace", the first of the two operations.
        let (mut new_workspace, new_repo) =
            pollster::block_on(Workspace::init_workspace_with_existing_repo(
                destination,
                workspace.repo_path(),
                &repo,
                &*jj_lib::default_backend_factories::default_working_copy_factory(),
                new_name.to_owned(),
                Some(workspace.workspace_name()),
            ))
            .map_err(mutation_err)?;
        // Keeps the Git worktree from tracking jj's own files.
        if is_colocated(&new_workspace, new_repo.store()) {
            std::fs::write(
                new_workspace.workspace_root().join(".jj/.gitignore"),
                "/*\n",
            )
            .map_err(|err| mutation_err(format!("could not write .jj/.gitignore: {err}")))?;
        }
        let sparse = workspace
            .working_copy()
            .sparse_patterns()
            .map_err(mutation_err)?
            .to_vec();
        let mut locked = pollster::block_on(new_workspace.start_working_copy_mutation())
            .map_err(mutation_err)?;
        pollster::block_on(locked.locked_wc().set_sparse_patterns(sparse)).map_err(mutation_err)?;
        let op_id = locked.locked_wc().old_operation_id().clone();
        pollster::block_on(locked.finish(op_id)).map_err(mutation_err)?;

        let mut tx = new_repo.start_transaction();
        let tree =
            pollster::block_on(merge_commit_trees(tx.repo(), &parents)).map_err(mutation_err)?;
        let parent_ids = parents.iter().map(|parent| parent.id().clone()).collect();
        let wc = pollster::block_on(tx.repo_mut().new_commit(parent_ids, tree).write())
            .map_err(mutation_err)?;
        pollster::block_on(tx.repo_mut().edit(new_name.to_owned(), &wc)).map_err(mutation_err)?;
        let description = format!(
            "create initial working-copy commit in workspace {}",
            new_name.as_symbol()
        );
        let new_repo = finish_mutation_by(
            &mut new_workspace,
            &new_repo,
            tx,
            description,
            workspace.workspace_name(),
        )?;
        let on: Vec<String> = parents
            .iter()
            .map(|p| display_id(new_repo.as_ref(), p))
            .collect();
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Created workspace {name} on {}", name_list(&on)),
            target_change: None,
        })
    }

    fn forget_workspace(&self, path: &Path, name: &str) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let ws_name = WorkspaceName::new(name);
        if repo.view().get_wc_commit_id(ws_name).is_none() {
            // The CLI only warns, and changes nothing.
            return Ok(MutationOutcome {
                operation_id: None,
                summary: format!("There is no workspace named {name}"),
                target_change: None,
            });
        }
        let mut tx = repo.start_transaction();
        pollster::block_on(tx.repo_mut().remove_workspace(ws_name)).map_err(mutation_err)?;
        let description = format!("forget workspace {}", ws_name.as_symbol());
        let new_repo = finish_workspace_change(&mut workspace, &repo, tx, description, None)?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Forgot workspace {name}"),
            target_change: None,
        })
    }
}

/// The commit description `update_stale_workspace` parks on a workspace
/// whose last-updated operation is lost — verbatim the CLI's, so anything
/// that recognizes `jj workspace update-stale` recovery commits recognizes
/// Jiji's too.
const RECOVERY_COMMIT_DESCRIPTION: &str = "RECOVERY COMMIT FROM `jj workspace update-stale`

This commit contains changes that were written to the working copy by an
operation that was subsequently lost (or was at least unavailable when you ran
`jj workspace update-stale`). Because the operation was lost, we don't know
what the parent commits are supposed to be. That means that the diff compared
to the current parents may contain changes from multiple commits.
";

/// Resolves an operation-id hex prefix — what `OperationItem.id` and
/// `MutationOutcome.operation_id` carry — against the loaded repo.
fn resolve_operation(
    repo: &Arc<ReadonlyRepo>,
    op_id: &str,
) -> Result<Operation, BackendError> {
    pollster::block_on(op_walk::resolve_op_with_repo(repo, op_id)).map_err(|err| match err {
        op_walk::OpsetEvaluationError::OpsetResolution(
            op_walk::OpsetResolutionError::NoSuchOperation(_)
            | op_walk::OpsetResolutionError::EmptyOperations(_),
        ) => BackendError::OperationMissing(op_id.to_owned()),
        err => BackendError::MutationFailed(err.to_string()),
    })
}

/// How revert/restore summaries name an operation: its description when it
/// has one (the timeline shows the same text), the short id otherwise.
fn op_label(op: &Operation) -> String {
    let description = op.metadata().description.lines().next().unwrap_or_default();
    if description.is_empty() {
        format!("operation {}", short_operation_id(op.id()))
    } else {
        format!("\u{201c}{description}\u{201d}")
    }
}

/// The portions of an earlier view revert/restore bring back. Git-tracking
/// state (imported git refs and HEAD) always stays current — it mirrors
/// what the backing git repo physically contains, which time travel does
/// not change; `finish_mutation`'s ref export then moves the real git
/// branches to match the restored bookmarks. Same as the CLI's default
/// `view_with_desired_portions_restored`.
fn view_with_git_state_kept(
    restored: &jj_lib::op_store::View,
    current: &jj_lib::op_store::View,
) -> jj_lib::op_store::View {
    jj_lib::op_store::View {
        head_ids: restored.head_ids.clone(),
        local_bookmarks: restored.local_bookmarks.clone(),
        local_tags: restored.local_tags.clone(),
        remote_views: restored.remote_views.clone(),
        git_refs: current.git_refs.clone(),
        git_heads: current.git_heads.iter()
            .filter(|(name, _)| restored.wc_commit_ids.contains_key(*name))
            .map(|(name, head)| (name.clone(), head.clone()))
            .collect(),
        wc_commit_ids: restored.wc_commit_ids.clone(),
    }
}

/// The change the workbench selection should follow after time travel: the
/// (possibly moved) working copy, the one stable anchor across arbitrary
/// view changes.
fn working_copy_change(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
) -> Result<Option<String>, BackendError> {
    repo.view()
        .get_wc_commit_id(workspace.workspace_name())
        .map(|id| display_id_of(repo.as_ref(), id))
        .transpose()
}

/// How `jj undo` and `jj redo` describe their operations, followed by the
/// full id of the operation they went back to. Both read their stacks back
/// from these words, so Jiji writes the CLI's own.
const UNDO_PREFIX: &str = "undo: restore to operation ";
const REDO_PREFIX: &str = "redo: restore to operation ";

/// The operation `op` went back to, when it is an undo or redo described
/// by one of `prefixes`.
fn restored_by(
    repo: &ReadonlyRepo,
    op: &Operation,
    prefixes: &[&str],
) -> Result<Option<Operation>, BackendError> {
    let description = &op.metadata().description;
    let Some(hex) = prefixes.iter().find_map(|p| description.strip_prefix(p)) else {
        return Ok(None);
    };
    let id = OperationId::try_from_hex(hex)
        .ok_or_else(|| mutation_err(format!("\u{201c}{description}\u{201d} names no operation")))?;
    pollster::block_on(repo.loader().load_operation(&id))
        .map(Some)
        .map_err(mutation_err)
}

/// `jj undo` and `jj redo` refuse an operation performed in another
/// workspace, and so do undo and redo here, with no
/// `--allow-cross-workspace`: Operations can still revert it.
fn refuse_other_workspace(
    workspace: &Workspace,
    op: &Operation,
    verb: &'static str,
) -> Result<(), BackendError> {
    match &op.metadata().workspace_name {
        Some(name) if name != workspace.workspace_name() => Err(BackendError::OtherWorkspace {
            verb,
            operation: short_operation_id(op.id()),
            workspace: name.as_str().to_owned(),
        }),
        _ => Ok(()),
    }
}

/// How undo and redo summaries name an operation: by the one whose state
/// it holds, past any undos and redos that went back to it, so undoing a
/// redo names what was redone rather than the redo. Only a name: where an
/// operation on the way is gone, it stops there.
fn stack_label(repo: &ReadonlyRepo, mut op: Operation) -> String {
    while let Ok(Some(restored)) = restored_by(repo, &op, &[UNDO_PREFIX, REDO_PREFIX]) {
        op = restored;
    }
    op_label(&op)
}

/// The tail `undo` and `redo` share: go back to `restored`'s view as the
/// CLI does, recorded with the description the next undo or redo reads.
fn restore_for_stack(
    workspace: &mut Workspace,
    repo: &Arc<ReadonlyRepo>,
    restored: &Operation,
    prefix: &str,
    summary: String,
) -> Result<MutationOutcome, BackendError> {
    let view = pollster::block_on(restored.view()).map_err(mutation_err)?;
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_view(view_with_git_state_kept(view.store_view(), repo.view().store_view()));
    let description = format!("{prefix}{}", restored.id().hex());
    let new_repo = finish_workspace_change(workspace, repo, tx, description, Some(&view))?;
    Ok(MutationOutcome {
        operation_id: Some(short_operation_id(new_repo.op_id())),
        summary,
        target_change: working_copy_change(workspace, &new_repo)?,
    })
}

/// Workspace membership lives in the operation log, Git worktrees do not.
/// Recreate only the link, HEAD and index. Never check out over edits left
/// in a forgotten folder. Redo and revert use the same path as forget.
fn finish_workspace_change(
    workspace: &mut Workspace,
    repo: &Arc<ReadonlyRepo>,
    mut tx: Transaction,
    description: String,
    restored: Option<&View>,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    let before = repo.view().wc_commit_ids();
    let after = tx.repo().view().wc_commit_ids();
    if before.keys().eq(after.keys()) {
        return finish_mutation(workspace, repo, tx, description);
    }
    let Ok(git_backend) = git::get_git_backend(repo.store()) else {
        return finish_mutation(workspace, repo, tx, description);
    };
    let options = git::GitSubprocessOptions::from_settings(workspace.settings())
        .map_err(|err| BackendError::ConfigInvalid(format!("git.executable-path: {err}")))?;
    let folders = repo.loader().workspace_store();
    let removed: Vec<_> = before.keys().filter(|name| !after.contains_key(*name))
        .filter_map(|name| folders.get_workspace_path(name).ok().flatten())
        .collect();
    let added: Vec<_> = after.iter().filter(|(name, _)| !before.contains_key(*name))
        .map(|(name, id)| (name.clone(), id.clone())).collect();
    let mut created = Vec::new();
    let result = (|| {
        for (name, id) in added {
            let linked = restored.is_some_and(|v| v.git_head(&name).is_present());
            let Some(folder) = folders.get_workspace_path(&name).map_err(mutation_err)? else {
                if linked {
                    return Err(mutation_err(format!("No folder recorded for {}", name.as_symbol())));
                }
                continue;
            };
            // An unborn HEAD has no git_heads entry. The ignore file is
            // written by workspace add only for colocated workspaces.
            if !linked && !folder.join(".jj/.gitignore").is_file() {
                continue;
            }
            let loader = DefaultWorkspaceLoaderFactory.create(&folder).map_err(mutation_err)?;
            if loader.repo_path().canonicalize().map_err(mutation_err)?
                != workspace.repo_path().canonicalize().map_err(mutation_err)?
                || folder.join(".git").symlink_metadata().is_ok()
            {
                return Err(mutation_err(format!("Cannot relink {} safely", folder.display())));
            }
            let wc = repo.store().get_commit(&id).map_err(mutation_err)?;
            git::create_worktree(repo.store(), options.clone(), &folder).map_err(mutation_err)?;
            created.push(folder.clone());
            git::reset_head(tx.repo_mut(), &name, &folder, (None, &wc)).block_on().map_err(mutation_err)?;
        }
        finish_mutation(workspace, repo, tx, description)
    })();
    for folder in if result.is_ok() { removed } else { created } {
        // A forgotten path may have been reused by an unrelated repository.
        if git_backend.open_git_repo_at_workdir(&folder).is_err() {
            continue;
        }
        if let Err(err) = git::unlink_worktree(repo.store(), options.clone(), &folder) {
            tracing::warn!(%err, folder = %folder.display(), "could not unlink the Git worktree");
        }
    }
    result
}

fn snapshot_err(err: impl std::fmt::Display) -> BackendError {
    BackendError::SnapshotFailed(err.to_string())
}

fn mutation_err(err: impl std::fmt::Display) -> BackendError {
    BackendError::MutationFailed(err.to_string())
}

/// jj stores non-empty descriptions newline-terminated; normalize before
/// comparing or writing so Jiji round-trips exactly like `jj describe`.
fn complete_newline(text: &str) -> String {
    let mut text = text.to_owned();
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    text
}

fn short_operation_id(op_id: &OperationId) -> String {
    op_id.hex().chars().take(12).collect()
}

fn check_operation(
    repo: &ReadonlyRepo,
    expected: Option<&str>,
    action: &str,
) -> Result<(), BackendError> {
    if expected.is_some_and(|id| id != short_operation_id(repo.op_id())) {
        return Err(BackendError::MutationFailed(format!(
            "The repository changed. Refresh and check the {action} again."
        )));
    }
    Ok(())
}

struct TrunkRef {
    name: String,
    remote: Option<String>,
    target: CommitId,
}

fn build_snapshot(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    view_choice: &SnapshotView,
    operations: &operations::Cache,
) -> Result<RepoSnapshot, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let view = repo.view();
    let store = repo.store();

    let wc_commit_id = view.get_wc_commit_id(workspace.workspace_name()).cloned();
    let trunk = resolve_trunk(workspace, repo_ref)?;

    // jj's mutable set: everything visible that is not an ancestor of
    // `immutable_heads()` (or the root). The expression comes from the
    // user's revset aliases, so custom immutability config behaves exactly
    // like the CLI — and mutations are gated by the same expression. Every
    // view computes it: it decides node kinds and workstreams even when the
    // lens draws something else.
    let immutable_heads = immutable_heads_expression(workspace, repo_ref)?;
    let mutable_expr: Arc<ResolvedRevsetExpression> = RevsetExpression::visible_heads()
        .ancestors()
        .minus(&immutable_heads.union(&RevsetExpression::root()).ancestors());
    // The user's own changes that someone else's branch holds: immutable
    // to jj, and still work in progress here. They are drawn and grouped
    // with the mutable set, so a stack does not vanish from the default
    // view the moment a fetch brings a branch that was pushed on top of
    // it; their kind stays immutable.
    let held_expr = held_expression(workspace, repo_ref)?;
    let own_expr = match &held_expr {
        Some(held) => mutable_expr.union(held),
        None => mutable_expr.clone(),
    };
    // Topological order, children before parents.
    let (mut own_ids, own_truncated) =
        capped_revisions(own_expr.clone(), repo_ref, MAX_MUTABLE_NODES)?;

    // The view lens: commits drawn beyond (or instead of) the mutable set.
    // Presets are ordinary revsets parsed with the user's alias context, so
    // `trunk()` and `mine()` mean exactly what they mean in the CLI.
    let (extra_ids, extra_truncated) = if let Some(text) = view_revset_text(view_choice) {
        let expr = resolve_revset_text(workspace, repo_ref, &text)
            .map_err(BackendError::RevsetInvalid)?;
        capped_revisions(expr, repo_ref, MAX_VIEW_NODES)?
    } else {
        (Vec::new(), false)
    };
    let truncated = extra_truncated || (view_choice.includes_all_workstreams() && own_truncated);

    // Commits the graph draws as first-class rows. Lens views that replace
    // the default set still pin the working copy — the "where am I" anchor
    // never disappears.
    let mut drawn_ids: Vec<CommitId> = Vec::new();
    let mut drawn_set: HashSet<CommitId> = HashSet::new();
    {
        let mut draw = |id: &CommitId| {
            if drawn_set.insert(id.clone()) {
                drawn_ids.push(id.clone());
            }
        };
        if view_choice.includes_all_workstreams() {
            own_ids.iter().for_each(&mut draw);
        }
        if let Some(wc) = &wc_commit_id {
            draw(wc);
        }
        extra_ids.iter().for_each(&mut draw);
    }
    let drawn_commits: Vec<Commit> = drawn_ids
        .iter()
        .map(|id| store.get_commit(id).map_err(snapshot_err))
        .collect::<Result<_, _>>()?;

    // Immutable commits the drawn work sits on (usually trunk). They give
    // the stack a visual base without dragging in deep history.
    let mut base_ids: Vec<CommitId> = Vec::new();
    let mut seen_bases: HashSet<CommitId> = HashSet::new();
    let add_base = |id: &CommitId, seen: &mut HashSet<CommitId>, out: &mut Vec<CommitId>| {
        if !drawn_set.contains(id) && seen.insert(id.clone()) {
            out.push(id.clone());
        }
    };
    for commit in &drawn_commits {
        for parent in commit.parent_ids() {
            add_base(parent, &mut seen_bases, &mut base_ids);
        }
    }
    if let Some(trunk) = &trunk {
        add_base(&trunk.target, &mut seen_bases, &mut base_ids);
    }
    let base_commits: Vec<Commit> = base_ids
        .iter()
        .map(|id| store.get_commit(id).map_err(snapshot_err))
        .collect::<Result<_, _>>()?;

    // A display cap limits rows. Mutability still comes from jj for
    // every commit drawn by a lens, as a base, or as the working copy.
    let members = |expr: &Arc<ResolvedRevsetExpression>| {
        let ids = own_ids
            .iter()
            .chain(&drawn_ids)
            .chain(&base_ids)
            .cloned()
            .collect();
        all_revisions::<HashSet<_>>(RevsetExpression::commits(ids).intersection(expr), repo_ref)
    };
    let held_set = held_expr
        .as_ref()
        .map(members)
        .transpose()?
        .unwrap_or_default();
    let mut own_set: HashSet<CommitId> = own_ids.iter().cloned().collect();
    let mutable_set = if own_truncated {
        members(&mutable_expr)?
    } else {
        own_set.difference(&held_set).cloned().collect()
    };
    if let Some(wc) = &wc_commit_id {
        if (mutable_set.contains(wc) || held_set.contains(wc)) && own_set.insert(wc.clone()) {
            own_ids.push(wc.clone());
        }
    }
    let own_commits: Vec<Commit> = own_ids
        .iter()
        .map(|id| store.get_commit(id).map_err(snapshot_err))
        .collect::<Result<_, _>>()?;
    let mutable_commits: Vec<Commit> = own_commits
        .iter()
        .filter(|commit| mutable_set.contains(commit.id()))
        .cloned()
        .collect();

    // Short display ids, computed once per commit. Commits of a divergent
    // change key by commit id so every node id stays unique (`GraphNode::id`).
    // Undrawn mutable commits are included: workstream summaries and
    // conflict items still name them under lens views that hide them.
    let mut change_ids: HashMap<CommitId, String> = HashMap::new();
    let mut divergent: HashSet<CommitId> = HashSet::new();
    for commit in drawn_commits
        .iter()
        .chain(&base_commits)
        .chain(own_commits.iter().filter(|c| !drawn_set.contains(c.id())))
    {
        if is_divergent(repo_ref, commit) {
            divergent.insert(commit.id().clone());
        }
        change_ids.insert(commit.id().clone(), node_id(repo_ref, commit));
    }

    // Divergence the user cannot resolve: the other commits of the
    // change are all someone else's to keep (see `old_copies_held`).
    let mut old_copies_held: HashSet<CommitId> = HashSet::new();
    for commit in own_commits.iter().filter(|c| divergent.contains(c.id())) {
        let others: Vec<CommitId> =
            pollster::block_on(repo_ref.resolve_change_id(commit.change_id()))
                .map_err(snapshot_err)?
                .map(|targets| {
                    targets
                        .visible_with_offsets()
                        .map(|(_, id)| id.clone())
                        .filter(|id| id != commit.id())
                        .collect()
                })
                .unwrap_or_default();
        if others.is_empty() || others.iter().any(|id| own_set.contains(id)) {
            continue;
        }
        // Trunk and tags can hold copies too. When the workstream list
        // was capped, another local copy may also be outside that list.
        let settled = settled_expression(workspace, repo_ref)?;
        let local_or_settled = if own_truncated { own_expr.union(&settled) } else { settled };
        let only_remote_copies = RevsetExpression::commits(others)
            .intersection(&local_or_settled)
            .evaluate(repo_ref)
            .map_err(snapshot_err)?
            .is_empty()
            .block_on()
            .map_err(snapshot_err)?;
        if only_remote_copies {
            old_copies_held.insert(commit.id().clone());
        }
    }

    let elided_links = elided_base_links(repo_ref, &base_commits, &change_ids);

    // Git tags keyed by target commit (colocated repos import them as local
    // tags). Read-only markers; a conflicted tag (concurrent imports moved
    // it two ways) surfaces on every candidate commit rather than hiding.
    let mut commit_tags: HashMap<CommitId, Vec<String>> = HashMap::new();
    for (name, target) in view.local_tags() {
        for id in target.present_adds() {
            commit_tags
                .entry(id.clone())
                .or_default()
                .push(name.as_str().to_owned());
        }
    }

    let commit_remote_bookmarks = remote_bookmarks_by_commit(view);

    // Node kinds stay honest under every lens: commits outside the mutable
    // set (landed work, teammates' branches) render — and gate actions — as
    // the immutable context they are, while a mutable commit a lens only
    // pulls in as a base (the pinned working copy's parent) keeps reading
    // as mutable.
    let nodes: Vec<GraphNode> = drawn_commits
        .iter()
        .chain(&base_commits)
        .map(|commit| {
            let kind = match wc_node_kind(commit.id(), &wc_commit_id) {
                NodeKind::WorkingCopy => NodeKind::WorkingCopy,
                _ if mutable_set.contains(commit.id()) => NodeKind::Mutable,
                _ => NodeKind::Immutable,
            };
            graph_node(
                repo_ref,
                view,
                commit,
                kind,
                held_set.contains(commit.id()),
                old_copies_held.contains(commit.id()),
                &trunk,
                &change_ids,
                &divergent,
                &elided_links,
                &commit_tags,
                &commit_remote_bookmarks,
            )
        })
        .collect();

    // Held changes group like mutable ones: a stack is one workstream
    // whether or not someone else's branch sits on part of it.
    let workstreams = build_workstreams(
        repo_ref,
        view,
        &own_commits,
        &own_set,
        &wc_commit_id,
        &trunk,
        &change_ids,
    );

    let mut conflicts = conflicts::inbox(&mutable_commits, wc_commit_id.as_ref(), &change_ids);
    let bookmarks = build_bookmarks(repo_ref, &trunk, &mut conflicts, &mut change_ids)?;
    let operations = operations.build(repo)?;

    let current_name = workspace.workspace_name().as_str().to_owned();
    let staleness = current_workspace_staleness(workspace, repo)?;
    if staleness != Staleness::Fresh {
        let summary = match staleness {
            Staleness::OperationLost => {
                "This workspace's working copy was last updated by an operation the repo \
                 no longer has; recovering saves its files in a new commit"
                    .to_owned()
            }
            _ => "This workspace is stale: the repo has moved since its working copy \
                  was last updated"
                .to_owned(),
        };
        conflicts.push(ConflictItem {
            id: format!("workspace-{current_name}"),
            kind: ConflictKind::StaleWorkspace,
            summary,
            node_id: wc_commit_id.as_ref().and_then(|id| change_ids.get(id).cloned()),
            paths: Vec::new(),
            more_paths: 0,
            inherited: Default::default(),
            targets: Vec::new(),
            workspace: Some(current_name.clone()),
        });
    }

    let workspace_store = repo.loader().workspace_store();
    let workspaces = view
        .wc_commit_ids()
        .iter()
        .map(|(name, commit_id)| WorkspaceSummary {
            name: name.as_str().to_owned(),
            is_default: name.as_str() == "default",
            is_current: name.as_str() == current_name,
            // Sibling workspaces' staleness is undetectable from here (see
            // `current_workspace_staleness`); theirs stays `false`.
            is_stale: name.as_str() == current_name && staleness != Staleness::Fresh,
            working_copy_node: node_id_for(repo_ref, commit_id, &mut change_ids).ok(),
            // As `jj workspace list` reads it: a store it cannot read
            // leaves the folder unknown rather than failing the list.
            path: workspace_store
                .get_workspace_path(name)
                .ok()
                .flatten()
                .map(|path| path.display().to_string()),
        })
        .collect();

    // Both are drawn whatever the view: trunk's target is always a base,
    // and so is the parent of the pinned working copy.
    let trunk_target = trunk
        .as_ref()
        .and_then(|trunk| change_ids.get(&trunk.target).cloned());
    let working_copy_stands_for = drawn_commits
        .iter()
        .find(|commit| Some(commit.id()) == wc_commit_id.as_ref())
        .and_then(|wc| disposable_working_copy_parent(repo_ref, workspace.workspace_name(), wc))
        .and_then(|parent| change_ids.get(&parent).cloned());

    let repo_path = workspace.workspace_root().display().to_string();
    let repo_name = workspace
        .workspace_root()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| repo_path.clone());

    Ok(RepoSnapshot {
        repo_path,
        repo_name,
        backend: "jj-lib".to_owned(),
        view: view_choice.clone(),
        truncated,
        trunk_bookmark: trunk.as_ref().map(|t| t.name.clone()).unwrap_or_default(),
        working_copy: wc_commit_id
            .as_ref()
            .and_then(|id| change_ids.get(id).cloned())
            .unwrap_or_default(),
        workspaces,
        workstreams,
        nodes,
        bookmarks,
        git_remotes: git_remotes(store),
        conflicts,
        operations,
        resolve_tool: crate::merge_tool::available_tool_name(workspace.settings()),
        taken_over: taken::taken_over_in_view(workspace, view),
        trunk_target,
        working_copy_stands_for,
    })
}

/// The one parent a disposable working copy stands for
/// (`RepoSnapshot::working_copy_stands_for`), or `None` when leaving the
/// working copy would keep it. The test is jj's own, which jj-lib keeps
/// private (`MutableRepo::maybe_abandon_wc_commit`, 0.45): the commit is
/// discardable (empty, with no description), nothing else refers to it
/// (another workspace, a local bookmark, a local tag), and it is a head,
/// so no child rests on it, drawn or not. A merge has no one parent to
/// stand for, and standing for the root would start work on nothing.
fn disposable_working_copy_parent(
    repo: &dyn Repo,
    workspace_name: &WorkspaceName,
    wc: &Commit,
) -> Option<CommitId> {
    let view = repo.view();
    let [parent] = wc.parent_ids() else {
        return None;
    };
    if parent == repo.store().root_commit_id()
        || !wc.description().is_empty()
        || !view.heads().contains(wc.id())
    {
        return None;
    }
    let referenced = view
        .wc_commit_ids()
        .iter()
        .filter(|&(name, _)| name != workspace_name)
        .map(|(_, id)| id)
        .chain(view.local_bookmarks().flat_map(|(_, target)| target.present_adds()))
        .chain(view.local_tags().flat_map(|(_, target)| target.present_adds()))
        .any(|id| id == wc.id());
    (!referenced && commit_is_empty(repo, wc)).then(|| parent.clone())
}

/// Remote bookmarks by the commit they are on, each as `name@remote`, in
/// the order `GraphNode::remote_bookmarks` promises. jj's `git` remote is
/// left out. A conflicted remote bookmark is listed on every commit it
/// may be on, as a conflicted tag is.
fn remote_bookmarks_by_commit(view: &View) -> HashMap<CommitId, Vec<String>> {
    let mut refs: Vec<_> = view
        .all_remote_bookmarks()
        .filter(|(symbol, _)| symbol.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO)
        .map(|(symbol, reference)| (symbol.name.as_str(), symbol.remote.as_str(), reference))
        .collect();
    refs.sort_by_key(|&(name, remote, _)| (name, remote_rank(remote), remote));
    let mut by_commit: HashMap<CommitId, Vec<String>> = HashMap::new();
    for (name, remote, reference) in refs {
        for id in reference.target.present_adds() {
            by_commit
                .entry(id.clone())
                .or_default()
                .push(format!("{name}@{remote}"));
        }
    }
    by_commit
}

/// The repo's configured git remotes, read from the git backend's config —
/// colocated and internal git backends alike. jj's hidden `git` remote for
/// the colocated repo is excluded, like everywhere else it is hidden.
/// Repos without a git backend have none.
fn git_remotes(store: &Arc<Store>) -> Vec<GitRemote> {
    let Ok(git_backend) = git::get_git_backend(store) else {
        return Vec::new();
    };
    let git_repo = git_backend.git_repo();
    let config = git_repo.config_snapshot();
    git_repo
        .remote_names()
        .iter()
        .map(|name| name.to_string())
        .filter(|name| name != REMOTE_NAME_FOR_LOCAL_GIT_REPO.as_str())
        .filter_map(|name| {
            let url = config.string(format!("remote.{name}.url").as_str())?;
            let push_url = git_repo.find_remote(name.as_str()).ok().and_then(|remote| {
                let mut urls = remote.urls(gix::remote::Direction::Push);
                let first = urls.next()?;
                urls.next().is_none().then(|| first.to_string())
            });
            Some(GitRemote {
                name,
                push_url,
                url: url.to_string(),
            })
        })
        .collect()
}

/// Snapshot node ids are shortened reverse-hex change ids — except for
/// divergent changes, whose nodes key by forward-hex commit ids (see
/// `GraphNode::id`). The alphabets are disjoint (k–z vs 0–9a–f), so an id
/// string is unambiguously one or the other. The read path serves either:
/// a divergent change id resolves to its first visible commit, which is
/// fine for inspection the UI no longer relies on (divergent nodes always
/// arrive here as commit ids).
fn resolve_change_commit(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
) -> Result<Commit, BackendError> {
    let missing = || BackendError::ChangeMissing(change_id.to_owned());
    if let Some(prefix) = change_id_prefix(change_id) {
        let commit_id = match pollster::block_on(repo.as_ref().resolve_change_id_prefix(&prefix))
            .map_err(snapshot_err)?
        {
            PrefixResolution::SingleMatch(targets) => targets
                .visible_with_offsets()
                .next()
                .map(|(_, id)| id.clone()),
            _ => None,
        }
        .ok_or_else(missing)?;
        return repo.store().get_commit(&commit_id).map_err(snapshot_err);
    }
    let commit_id = resolve_commit_id(repo, change_id)?.ok_or_else(missing)?;
    repo.store().get_commit(&commit_id).map_err(snapshot_err)
}

/// Like `resolve_change_commit`, but with the mutation rules: a change id
/// that is divergent is refused (rewriting one arbitrary side would
/// silently pick a winner), while an explicit commit id picks one side of
/// a divergence deliberately — exactly how the CLI operates on divergent
/// changes, and how they are resolved (abandon or rewrite one copy). One
/// curated deviation: a commit id that is no longer visible (a stale
/// snapshot's node after a rewrite) is refused, where the CLI would rewrite
/// the hidden commit and *create* divergence — surprising from a GUI click.
fn resolve_change_commit_for_mutation(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
) -> Result<Commit, BackendError> {
    let missing = || BackendError::ChangeMissing(change_id.to_owned());
    if let Some(prefix) = change_id_prefix(change_id) {
        let targets = match pollster::block_on(repo.as_ref().resolve_change_id_prefix(&prefix))
            .map_err(snapshot_err)?
        {
            PrefixResolution::SingleMatch(targets) => targets,
            _ => return Err(missing()),
        };
        let mut visible = targets.visible_with_offsets();
        let commit_id = visible.next().map(|(_, id)| id.clone()).ok_or_else(missing)?;
        if visible.next().is_some() {
            return Err(BackendError::MutationFailed(format!(
                "change {change_id} is divergent; pick one of its commits"
            )));
        }
        return repo.store().get_commit(&commit_id).map_err(snapshot_err);
    }
    let commit_id = resolve_commit_id(repo, change_id)?.ok_or_else(missing)?;
    let commit = repo.store().get_commit(&commit_id).map_err(snapshot_err)?;
    let visible = pollster::block_on(repo.as_ref().resolve_change_id(commit.change_id()))
        .map_err(snapshot_err)?
        .is_some_and(|targets| targets.has_visible(commit.id()));
    if !visible {
        return Err(BackendError::MutationFailed(format!(
            "commit {change_id} has been rewritten; refresh and try again"
        )));
    }
    Ok(commit)
}

/// Parses an id string as a reverse-hex change-id prefix. Returns `None`
/// for forward-hex commit ids (and anything else), which resolve through
/// `resolve_commit_id` instead. Empty strings parse as an empty prefix and
/// resolve as ambiguous, so they fail cleanly either way.
fn change_id_prefix(id: &str) -> Option<HexPrefix> {
    if id.is_empty() {
        return None;
    }
    HexPrefix::try_from_reverse_hex(id)
}

/// Resolves a forward-hex commit-id prefix, hidden commits included (like
/// jj, which lets you inspect rewritten-away commits by id).
fn resolve_commit_id(
    repo: &Arc<ReadonlyRepo>,
    id: &str,
) -> Result<Option<CommitId>, BackendError> {
    let Some(prefix) = (!id.is_empty()).then(|| HexPrefix::try_from_hex(id)).flatten() else {
        return Ok(None);
    };
    match pollster::block_on(repo.index().resolve_commit_id_prefix(&prefix))
        .map_err(snapshot_err)?
    {
        PrefixResolution::SingleMatch(commit_id) => Ok(Some(commit_id)),
        _ => Ok(None),
    }
}

/// Parses and resolves one revset expression with the user's alias context —
/// the same parsing the CLI does for a `-r` argument. Errors come back as
/// the full cause chain: revset errors carry their useful detail ("no such
/// function", the offending span) in `source()`, not `Display`.
fn resolve_revset_text(
    workspace: &Workspace,
    repo: &dyn Repo,
    text: &str,
) -> Result<Arc<ResolvedRevsetExpression>, String> {
    resolve_revset_with(workspace, repo, text, &revset_aliases(workspace.settings()))
}

/// [`resolve_revset_text`] with the aliases given, in place of the user's:
/// the user's with one of the caller's own laid over them, or none at all,
/// so that every name in `text` is jj's own function whatever the user's
/// configuration calls by that name.
fn resolve_revset_with(
    workspace: &Workspace,
    repo: &dyn Repo,
    text: &str,
    aliases: &RevsetAliasesMap,
) -> Result<Arc<ResolvedRevsetExpression>, String> {
    let settings = workspace.settings();
    let path_converter = RepoPathUiConverter::Fs {
        cwd: workspace.workspace_root().to_owned(),
        base: workspace.workspace_root().to_owned(),
    };
    let extensions = RevsetExtensions::default();
    let context = RevsetParseContext {
        aliases_map: aliases,
        local_variables: HashMap::new(),
        user_email: settings.user_email(),
        current_time: jiff::ZonedDateTime::now(),
        default_ignored_remote: Some(REMOTE_NAME_FOR_LOCAL_GIT_REPO),
        fileset_aliases_map: &fileset_aliases(settings),
        extensions: &extensions,
        workspace: Some(RevsetWorkspaceContext {
            path_converter: &path_converter,
            workspace_name: workspace.workspace_name(),
        }),
    };
    let parsed = revset::parse(&mut RevsetDiagnostics::new(), text, &context)
        .map_err(|err| error_chain(&err))?;
    let symbol_resolver = SymbolResolver::new(repo, extensions.symbol_resolvers());
    parsed
        .resolve_user_expression(repo, &symbol_resolver)
        .block_on()
        .map(|resolved| resolved.into_inner().0)
        .map_err(|err| error_chain(&err))
}

/// An error and its `source()` chain as one line, for surfaces that render
/// a single message.
fn error_chain(err: &dyn std::error::Error) -> String {
    let mut text = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        text.push_str(&format!(": {cause}"));
        source = cause.source();
    }
    text
}

/// Commits under a local bookmark that are not part of trunk and that jj
/// calls immutable. Nearly always none, and cheap to ask: a range near the
/// tips. Only when there are some is [`settled_expression`] worked out.
const IMMUTABLE_UNDER_BOOKMARKS: &str =
    "(present(trunk())..bookmarks()) & ::immutable_heads()";

/// jj's function for the remote branches that are no bookmarks here. Their
/// commits are the ones that may be someone else's.
const UNTRACKED_REMOTE_BOOKMARKS: &str = "untracked_remote_bookmarks";

/// The untracked remote bookmarks that are someone else's work the user
/// built on. An untracked remote bookmark strictly below a local bookmark,
/// and not at one, is of that kind. One that is at a local bookmark, above
/// one, or off to the side rests on the user's own work and settles
/// nothing by itself.
const BASES_OF_OTHERS: &str = "untracked_remote_bookmarks() & (::(bookmarks()-) ~ bookmarks())";

/// Trunk, as the user's configuration names it, and the root.
const TRUNK_AND_ROOT: &str = "present(trunk()) | root()";

/// What is immutable for good, as opposed to held: trunk, someone else's
/// work that the user built on, and everything the user's
/// `immutable_heads()` names for a reason of its own. A tag keeps its
/// commit immutable whoever's branch also rests there, and so does
/// anything a configuration adds.
///
/// The last is that very alias, asked with jj's
/// `untracked_remote_bookmarks()` counting for nothing: an alias of that
/// name, defined as `none()`, is laid over the user's for the one
/// evaluation, and the user's definition is otherwise evaluated as
/// written. That can be asked only where it is certain what it sets
/// aside. It is not when the user's configuration defines a helper of
/// that name itself: what it names is then the user's own reason, and it
/// would be replaced whole. And it is not when the expression calls the
/// function with an argument: an alias shadows a function by name,
/// whatever its arguments, and takes none by keyword, so the evaluation
/// fails. In both cases nothing is taken apart. Settled is then exactly
/// what jj calls immutable: nothing is held, nothing a landing does
/// rewrites under it, and nothing is refused that jj would allow. A
/// configuration that names remote branches some other way
/// (`remote_bookmarks()`) ends the same: the override does not touch them.
fn settled_expression(
    workspace: &Workspace,
    repo: &dyn Repo,
) -> Result<Arc<ResolvedRevsetExpression>, BackendError> {
    let mut aliases = revset_aliases(workspace.settings());
    let own_helper = aliases
        .function_names()
        .any(|name| name == UNTRACKED_REMOTE_BOOKMARKS);
    let set_aside = if own_helper {
        None
    } else {
        aliases
            .insert(format!("{UNTRACKED_REMOTE_BOOKMARKS}()"), "none()", None)
            .ok()
            .and_then(|()| resolve_revset_with(workspace, repo, "immutable_heads()", &aliases).ok())
    };
    let heads = match set_aside {
        // Their branches are out. Back in come the ones that are someone
        // else's work the user built on.
        Some(for_its_own_reasons) => {
            let bases = resolve_revset_text(workspace, repo, BASES_OF_OTHERS)
                .map_err(BackendError::RevsetInvalid)?;
            for_its_own_reasons.union(&bases)
        }
        // As written, and as jj reads it. A configuration that is broken
        // altogether fails here as it does everywhere else.
        None => immutable_heads_expression(workspace, repo)?,
    };
    let trunk = resolve_revset_text(workspace, repo, TRUNK_AND_ROOT)
        .map_err(BackendError::RevsetInvalid)?;
    Ok(heads.union(&trunk).ancestors())
}

/// The user's own changes that someone else's branch holds: under a local
/// bookmark, not part of trunk, and immutable only because an untracked
/// remote bookmark has them in its history (jj's default
/// `immutable_heads()` counts every untracked remote bookmark). That is
/// what a fetch leaves when someone pushed a branch on top of a stack.
fn held_expression(
    workspace: &Workspace,
    repo: &dyn Repo,
) -> Result<Option<Arc<ResolvedRevsetExpression>>, BackendError> {
    let candidates = resolve_revset_text(workspace, repo, IMMUTABLE_UNDER_BOOKMARKS)
        .map_err(BackendError::RevsetInvalid)?;
    let any = candidates.clone().evaluate(repo).map_err(snapshot_err)?;
    if any.is_empty().block_on().map_err(snapshot_err)? {
        return Ok(None);
    }
    Ok(Some(candidates.minus(&settled_expression(workspace, repo)?)))
}

/// Someone else's commits: in the history of a remote branch that is no
/// bookmark here, and under no local bookmark. Said with
/// `untracked_remote_bookmarks()` and not with `immutable_heads()`: a
/// commit that is immutable for another reason (a tag, the user's own
/// configuration) is not someone else's on that account, and is never
/// hidden or skipped as if it were. And said in jj's own words, with no
/// alias of the user's: a helper of that name in a configuration says
/// what the user wants immutable, not whose a commit is.
fn someone_elses_expression(
    workspace: &Workspace,
    repo: &dyn Repo,
) -> Result<Arc<ResolvedRevsetExpression>, BackendError> {
    resolve_revset_with(
        workspace,
        repo,
        "::untracked_remote_bookmarks() ~ ::bookmarks()",
        &RevsetAliasesMap::new(),
    )
    .map_err(BackendError::RevsetInvalid)
}

/// Parses and resolves the user's `immutable_heads()` revset alias. This is
/// the immutability boundary: the snapshot's mutable set and every mutation
/// gate evaluate the same expression, so broken config is a hard error
/// rather than a silent fall back to defaults the user overrode.
fn immutable_heads_expression(
    workspace: &Workspace,
    repo: &dyn Repo,
) -> Result<Arc<ResolvedRevsetExpression>, BackendError> {
    resolve_revset_text(workspace, repo, "immutable_heads()").map_err(|err| {
        BackendError::ConfigInvalid(format!("revset-aliases.\"immutable_heads()\": {err}"))
    })
}

/// The revset a view lens draws, or `None` for the default pipeline. The
/// expressions are parsed with the user's alias context, so `trunk()` and
/// `immutable_heads()` overrides apply exactly as in the CLI.
fn view_revset_text(view: &SnapshotView) -> Option<String> {
    match view {
        SnapshotView::Workstreams => None,
        // Every bookmarked line of work, local or remote, back to where it
        // left trunk. The trunk guard is `present()` so bookmarkless repos
        // still answer.
        SnapshotView::Team => {
            Some("::(remote_bookmarks() | bookmarks()) ~ ::present(trunk())".to_owned())
        }
        SnapshotView::Recent => Some(r#"committer_date(after:"2 weeks ago")"#.to_owned()),
        SnapshotView::Mine => Some("mine()".to_owned()),
        SnapshotView::Trunk => Some("::present(trunk())".to_owned()),
        SnapshotView::All => Some("all()".to_owned()),
        SnapshotView::Custom { revset } => Some(revset.clone()),
    }
}

fn check_mutable(
    workspace: &Workspace,
    repo: &dyn Repo,
    commit: &Commit,
    display_id: &str,
) -> Result<(), BackendError> {
    let immutable_heads = immutable_heads_expression(workspace, repo)?;
    let immutable = immutable_heads.union(&RevsetExpression::root()).ancestors();
    let expr = RevsetExpression::commits(vec![commit.id().clone()]).intersection(&immutable);
    let revset = expr.evaluate(repo).map_err(snapshot_err)?;
    match revset.iter_blocking().next() {
        None => Ok(()),
        Some(Ok(_)) => Err(BackendError::ImmutableChange(display_id.to_owned())),
        Some(Err(err)) => Err(snapshot_err(err)),
    }
}

/// The check landing uses in place of [`check_mutable`]: a commit jj calls
/// immutable may still be moved or swept when it is immutable only on
/// account of someone else's branch (see [`held_commit_ids`]). Landed
/// history, tagged commits and other people's work that the user built on
/// stay refused. The caller names commits of the stack it lands, so this
/// never lets through a commit that is someone else's to rewrite.
fn check_not_settled(
    workspace: &Workspace,
    repo: &dyn Repo,
    commit: &Commit,
    display_id: &str,
) -> Result<(), BackendError> {
    let settled = settled_expression(workspace, repo)?;
    let expr = RevsetExpression::commits(vec![commit.id().clone()]).intersection(&settled);
    let revset = expr.evaluate(repo).map_err(snapshot_err)?;
    match revset.iter_blocking().next() {
        None => Ok(()),
        Some(Ok(_)) => Err(BackendError::ImmutableChange(display_id.to_owned())),
        Some(Err(err)) => Err(snapshot_err(err)),
    }
}

/// The untracked remote bookmarks that have any of `commits` in their
/// history, as `name@remote`, in name order: whose branches still build
/// on those commits.
fn branches_resting_on(repo: &dyn Repo, commits: &[CommitId]) -> Result<Vec<String>, BackendError> {
    let mut branches: Vec<(String, Vec<CommitId>)> = Vec::new();
    for (symbol, reference) in repo.view().all_remote_bookmarks() {
        if symbol.remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO
            || reference.state == RemoteRefState::Tracked
        {
            continue;
        }
        let targets: Vec<CommitId> = reference.target.present_adds().cloned().collect();
        if !targets.is_empty() {
            let name = format!("{}@{}", symbol.name.as_str(), symbol.remote.as_str());
            branches.push((name, targets));
        }
    }
    if branches.is_empty() || commits.is_empty() {
        return Ok(Vec::new());
    }
    // One question for all of them, however many branches the remote
    // has: which of the commits they point at have any of `commits` at or
    // below them. (A branch may point at a commit hidden here; named in
    // the expression, it is looked at as if it were visible.)
    let heads: Vec<CommitId> = branches
        .iter()
        .flat_map(|(_, targets)| targets.iter().cloned())
        .collect();
    let resting: HashSet<CommitId> = RevsetExpression::commits(heads)
        .intersection(&RevsetExpression::commits(commits.to_vec()).descendants())
        .evaluate(repo)
        .map_err(snapshot_err)?
        .iter_blocking()
        .collect::<Result<_, _>>()
        .map_err(snapshot_err)?;
    let mut names: Vec<String> = branches
        .into_iter()
        .filter(|(_, targets)| targets.iter().any(|id| resting.contains(id)))
        .map(|(name, _)| name)
        .collect();
    names.sort();
    Ok(names)
}

/// What `new_merge_change` refuses in its parents; `ids` are the names
/// the caller gave them, for the message. jj refuses the root too, and
/// drops a commit named twice without a word. Parents that are in one
/// another's history are kept, as jj keeps them.
fn check_merge_parents(
    repo: &dyn Repo,
    ids: &[String],
    parents: &[Commit],
) -> Result<(), BackendError> {
    if parents.len() < 2 {
        return Err(BackendError::MutationFailed(
            "a merge needs at least two parents".into(),
        ));
    }
    for (at, parent) in parents.iter().enumerate() {
        if parent.id() == repo.store().root_commit_id() {
            return Err(BackendError::MutationFailed(
                "the root commit cannot be a parent of a merge".into(),
            ));
        }
        if parents[..at].iter().any(|earlier| earlier.id() == parent.id()) {
            return Err(BackendError::MutationFailed(format!(
                "{} is named twice; a merge takes each parent once",
                ids[at]
            )));
        }
    }
    Ok(())
}

/// The tail every mutation shares: rebase descendants, keep the backing git
/// repo in sync (colocated HEAD, exported refs), commit the transaction as
/// one operation, then update the on-disk working-copy state so CLI
/// workspaces do not go stale when the working-copy commit was rewritten.
fn finish_mutation(
    workspace: &mut Workspace,
    repo: &Arc<ReadonlyRepo>,
    tx: Transaction,
    op_description: String,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    let ws_name = workspace.workspace_name().to_owned();
    finish_mutation_by(workspace, repo, tx, op_description, &ws_name)
}

/// `finish_mutation` with the operation attributed to the workspace `by`,
/// which need not be the one whose working copy it updates: a workspace
/// added from another is the other one's doing, as in the CLI.
fn finish_mutation_by(
    workspace: &mut Workspace,
    repo: &Arc<ReadonlyRepo>,
    mut tx: Transaction,
    op_description: String,
    by: &WorkspaceName,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;

    let ws_name = workspace.workspace_name().to_owned();
    let old_wc_id = repo.view().get_wc_commit_id(&ws_name).cloned();
    let new_wc_id = tx.repo().view().get_wc_commit_id(&ws_name).cloned();
    let wc_moved = new_wc_id.is_some() && old_wc_id != new_wc_id;
    let old_wc = old_wc_id
        .map(|id| repo.store().get_commit(&id))
        .transpose()
        .map_err(mutation_err)?;

    if git::get_git_backend(repo.store()).is_ok() {
        // In a colocated repo git HEAD tracks the working copy's parent;
        // leaving it behind would make plain git see a stale checkout.
        if is_colocated(workspace, repo.store()) && wc_moved {
            let new_wc = tx
                .repo()
                .store()
                .get_commit(new_wc_id.as_ref().expect("wc_moved implies a working copy"))
                .map_err(mutation_err)?;
            pollster::block_on(git::reset_head(
                tx.repo_mut(),
                &ws_name,
                workspace.workspace_root(),
                (old_wc.as_ref(), &new_wc),
            ))
            .map_err(mutation_err)?;
        }
        let stats = git::export_refs(tx.repo_mut()).map_err(mutation_err)?;
        if !stats.failed_bookmarks.is_empty() {
            tracing::warn!(failed = stats.failed_bookmarks.len(), "some git refs failed to export");
        }
    }

    // Each operation names its workspace, as the CLI's do, so that undo and
    // redo in another workspace refuse it.
    tx.set_workspace_name(by);
    let new_repo = pollster::block_on(tx.commit(op_description)).map_err(mutation_err)?;

    if wc_moved {
        let new_wc_id = new_repo
            .view()
            .get_wc_commit_id(&ws_name)
            .expect("working copy still present after commit")
            .clone();
        let new_commit = new_repo.store().get_commit(&new_wc_id).map_err(mutation_err)?;
        // Passing the old tree makes the checkout refuse to proceed if some
        // other client moved the working copy underneath us.
        let old_tree = old_wc.map(|commit| commit.tree());
        pollster::block_on(workspace.check_out(
            new_repo.op_id().clone(),
            old_tree.as_ref(),
            &new_commit,
        ))
        .map_err(mutation_err)?;
    }
    Ok(new_repo)
}

/// Why the current workspace's on-disk working copy no longer matches the
/// repo: another client (usually a jj command run from a different
/// workspace) moved the repo forward without this working copy being
/// updated, or the operation the working copy was last updated at is gone
/// from the op store entirely (garbage-collected or corrupted).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Staleness {
    Fresh,
    Behind,
    OperationLost,
}

/// Unlocked staleness check for the loaded workspace, following the CLI's
/// `WorkingCopyFreshness::check_stale` rules: same operation (or same
/// checked-out tree) is fresh; a working copy whose recorded operation is
/// an ancestor of the repo's — with a different tree checked out — is
/// stale, and so is one on a sibling operation. Reads only the recorded
/// working-copy state, no lock, so every snapshot can afford it. Sibling
/// workspaces keep this state in their own roots, invisible from here —
/// only the current workspace's staleness is detectable.
fn current_workspace_staleness(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
) -> Result<Staleness, BackendError> {
    let wc = workspace.working_copy();
    if wc.operation_id() == repo.op_id() {
        return Ok(Staleness::Fresh);
    }
    let wc_op = match pollster::block_on(repo.loader().load_operation(wc.operation_id())) {
        Ok(op) => op,
        Err(OpStoreError::ObjectNotFound { .. }) => return Ok(Staleness::OperationLost),
        Err(err) => return Err(snapshot_err(err)),
    };
    let repo_op = repo.operation();
    let ancestor = pollster::block_on(dag_walk_async::closest_common_nodes(
        [wc_op.clone()],
        [repo_op.clone()],
        |op: &Operation| op.id().clone(),
        async |op: &Operation| op.parents().await,
    ))
    .map_err(snapshot_err)?
    .into_iter()
    .next();
    match ancestor {
        // The working copy is *newer* than the repo we loaded; the next
        // load-at-head catches up. Not stale.
        Some(ancestor) if ancestor.id() == repo_op.id() => Ok(Staleness::Fresh),
        Some(ancestor) if ancestor.id() == wc_op.id() => {
            // The repo moved ahead of the working copy. Only an actual tree
            // difference makes that stale — mutations that never touch `@`
            // leave the recorded operation behind on purpose.
            let Some(wc_commit_id) = repo.view().get_wc_commit_id(workspace.workspace_name())
            else {
                return Ok(Staleness::Fresh); // no longer listed; nothing to update
            };
            let wc_commit = repo.store().get_commit(wc_commit_id).map_err(snapshot_err)?;
            let wc_tree = wc.tree().map_err(snapshot_err)?;
            if wc_tree.tree_ids() == wc_commit.tree_ids() {
                Ok(Staleness::Fresh)
            } else {
                Ok(Staleness::Behind)
            }
        }
        // A sibling operation (or unrelated history): recovery works the
        // same as for a working copy left behind.
        _ => Ok(Staleness::Behind),
    }
}

/// CLI parity for the start of every command: bring the loaded repo up to
/// date with the world outside jj's own view. In a colocated workspace an
/// externally-moved git HEAD imports first (so on-disk edits attribute to a
/// working copy on the right parent), then the working copy snapshots, then
/// externally-moved git refs import. Each step records its own operation,
/// exactly like the CLI; when nothing moved, nothing is recorded.
fn sync_workspace(
    workspace: &mut Workspace,
    repo: Arc<ReadonlyRepo>,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    let repo = import_git_head(workspace, repo)?;
    let repo = snapshot_working_copy(workspace, repo)?;
    import_git_refs(workspace, repo)
}

/// Whether the workspace shares its working copy with a git checkout (the
/// repo is git-backed and git's workdir is the workspace root). Only then
/// does the CLI auto-import git state on every command.
fn is_colocated(workspace: &Workspace, store: &Arc<Store>) -> bool {
    git::get_git_backend(store).is_ok_and(|backend| {
        backend
            .open_git_repo_at_workdir(workspace.workspace_root())
            .is_ok()
    })
}

/// Imports an externally-moved git HEAD (someone ran `git checkout` or
/// `git commit` in the colocated checkout), mirroring the CLI: check out a
/// new working-copy commit on the new HEAD and reset the recorded
/// working-copy state to it without touching files — git already updated
/// them, and the snapshot that follows records any leftover edits onto the
/// right parent. A discardable old working copy is abandoned.
fn import_git_head(
    workspace: &mut Workspace,
    repo: Arc<ReadonlyRepo>,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    if !is_colocated(workspace, repo.store()) {
        return Ok(repo);
    }
    let ws_name = workspace.workspace_name().to_owned();
    let mut tx = repo.start_transaction();
    tx.set_workspace_name(&ws_name);
    pollster::block_on(git::import_head(
        tx.repo_mut(),
        &ws_name,
        workspace.workspace_root(),
    ))
    .map_err(mutation_err)?;
    if !tx.repo().has_changes() {
        return Ok(repo);
    }
    let new_git_head = tx.repo().view().git_head(&ws_name).clone();
    let Some(new_git_head_id) = new_git_head.as_normal().cloned() else {
        // HEAD became unborn or conflicted; record the import as-is.
        return pollster::block_on(tx.commit("import git head")).map_err(mutation_err);
    };
    let new_git_head_commit = tx
        .repo()
        .store()
        .get_commit(&new_git_head_id)
        .map_err(mutation_err)?;
    pollster::block_on(tx.repo_mut().check_out(ws_name, &new_git_head_commit))
        .map_err(mutation_err)?;
    let mut locked_ws = pollster::block_on(workspace.start_working_copy_mutation())
        .map_err(mutation_err)?;
    pollster::block_on(locked_ws.locked_wc().reset(&new_git_head_commit))
        .map_err(mutation_err)?;
    pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;
    let new_repo = pollster::block_on(tx.commit("import git head")).map_err(mutation_err)?;
    pollster::block_on(locked_ws.finish(new_repo.op_id().clone()))
        .map_err(mutation_err)?;
    Ok(new_repo)
}

/// Imports externally-moved git refs (branches moved by `git commit`, new
/// branches, an external `git fetch`'s remote-tracking refs), with the
/// CLI's options: `git.auto-local-bookmark` and
/// `git.abandon-unreachable-commits` from settings. Newly-abandoned commits
/// rebase descendants through the shared mutation tail, which also keeps
/// the working copy checked out if it was rewritten.
fn import_git_refs(
    workspace: &mut Workspace,
    repo: Arc<ReadonlyRepo>,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    if !is_colocated(workspace, repo.store()) {
        return Ok(repo);
    }
    let options = git_import_options(workspace.settings())?;
    let mut tx = repo.start_transaction();
    let stats = pollster::block_on(git::import_refs(tx.repo_mut(), &options)).map_err(mutation_err)?;
    if !stats.failed_ref_names.is_empty() {
        tracing::warn!(
            count = stats.failed_ref_names.len(),
            "some git refs failed to import"
        );
    }
    if !tx.repo().has_changes() {
        return Ok(repo);
    }
    finish_mutation(workspace, &repo, tx, "import git refs".to_owned())
}

/// The CLI's git-import options, shared by ref import and fetch:
/// `git.abandon-unreachable-commits`, `git.record-synthetic-predecessors`
/// and each remote's `remotes.<name>.auto-track-bookmarks`.
fn git_import_options(settings: &UserSettings) -> Result<git::GitImportOptions, BackendError> {
    let config_err = |name: &str, err: &dyn std::fmt::Display| {
        BackendError::ConfigInvalid(format!("{name}: {err}"))
    };
    let git_settings =
        git::GitSettings::from_settings(settings).map_err(|err| config_err("git", &err))?;
    let mut remote_auto_track_bookmarks = HashMap::new();
    for remote in settings.table_keys("remotes") {
        let remote = RemoteName::new(remote);
        if let Some(expr) = remote_fetch_expression(settings, remote, "auto-track-bookmarks")? {
            remote_auto_track_bookmarks.insert(remote.to_owned(), expr.to_matcher());
        }
    }
    Ok(git::GitImportOptions {
        abandon_unreachable_commits: git_settings.abandon_unreachable_commits,
        record_synthetic_predecessors: git_settings.record_synthetic_predecessors,
        remote_auto_track_bookmarks,
    })
}

/// CLI parity for the start of every mutation: record what is on disk into
/// the working-copy commit first, as its own "snapshot working copy"
/// operation, exactly like running any jj command would. Without this,
/// mutations that move `@` (edit, abandon, new) could overwrite or
/// misattribute edits the user made since the last jj command ran.
fn snapshot_working_copy(
    workspace: &mut Workspace,
    repo: Arc<ReadonlyRepo>,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    let ws_name = workspace.workspace_name().to_owned();
    let Some(wc_commit_id) = repo.view().get_wc_commit_id(&ws_name).cloned() else {
        return Ok(repo); // nothing checked out in this workspace
    };
    let wc_commit = repo.store().get_commit(&wc_commit_id).map_err(snapshot_err)?;

    let settings = workspace.settings().clone();
    let workspace_root = workspace.workspace_root().to_owned();
    let base_ignores = base_ignores(repo.store()).map_err(mutation_err)?;
    let config_err = |name: &str, err: &dyn std::fmt::Display| {
        BackendError::ConfigInvalid(format!("{name}: {err}"))
    };
    let auto_track = settings
        .get_string("snapshot.auto-track")
        .map_err(|err| config_err("snapshot.auto-track", &err))?;
    let path_converter = RepoPathUiConverter::Fs {
        cwd: workspace_root.clone(),
        base: workspace_root,
    };
    let fileset_ctx = FilesetParseContext {
        aliases_map: &fileset_aliases(&settings),
        path_converter: &path_converter,
    };
    let start_tracking = fileset::parse(&mut FilesetDiagnostics::new(), &auto_track, &fileset_ctx)
        .map_err(|err| config_err("snapshot.auto-track", &err))?
        .to_matcher();
    let HumanByteSize(max_new_file_size) = settings
        .get_value_with("snapshot.max-new-file-size", TryInto::try_into)
        .map_err(|err| config_err("snapshot.max-new-file-size", &err))?;

    let mut locked_ws = pollster::block_on(workspace.start_working_copy_mutation())
        .map_err(mutation_err)?;
    // The on-disk working copy must agree with the repo we loaded: same
    // operation, or at least the same tree (the recorded operation lags
    // behind after mutations that never touched `@`). Anything else means
    // another client moved the checkout — bail instead of mixing states.
    if locked_ws.locked_wc().old_operation_id() != repo.op_id()
        && locked_ws.locked_wc().old_tree().tree_ids() != wc_commit.tree_ids()
    {
        return Err(BackendError::StaleWorkspace(
            "the repo has moved since this workspace was last updated; \
             update the workspace from the Conflicts section first"
                .into(),
        ));
    }

    let options = SnapshotOptions {
        base_ignores,
        progress: None,
        start_tracking_matcher: start_tracking.as_ref(),
        force_tracking_matcher: &NothingMatcher,
        max_new_file_size,
    };
    let (new_tree, stats) =
        pollster::block_on(locked_ws.locked_wc().snapshot(&options)).map_err(mutation_err)?;
    if !stats.untracked_paths.is_empty() {
        tracing::warn!(
            count = stats.untracked_paths.len(),
            "files left untracked by working-copy snapshot"
        );
    }

    let repo = if new_tree.tree_ids() != wc_commit.tree_ids() {
        let mut tx = repo.start_transaction();
        tx.set_is_snapshot(true);
        tx.set_workspace_name(&ws_name);
        pollster::block_on(
            tx.repo_mut()
                .rewrite_commit(&wc_commit)
                .block_on()
                .set_tree(new_tree)
                .write(),
        )
        .map_err(mutation_err)?;
        pollster::block_on(tx.repo_mut().rebase_descendants()).map_err(mutation_err)?;
        pollster::block_on(tx.commit("snapshot working copy")).map_err(mutation_err)?
    } else {
        repo
    };
    pollster::block_on(locked_ws.finish(repo.op_id().clone()))
        .map_err(mutation_err)?;
    Ok(repo)
}

/// Global and repo-level gitignores, mirroring the CLI's base ignores:
/// `core.excludesFile` (defaulting to `~/.config/git/ignore`) plus the git
/// repo's `info/exclude`. Repos without a git backend get none.
fn base_ignores(store: &Arc<Store>) -> Result<Arc<GitIgnoreFile>, GitIgnoreError> {
    let mut ignores = GitIgnoreFile::empty();
    let Ok(git_backend) = git::get_git_backend(store) else {
        return Ok(ignores);
    };
    let home_dir = std::env::home_dir();
    let excludes_file = git_backend
        .git_repo()
        .config_snapshot()
        .string("core.excludesFile")
        .and_then(|value| {
            std::str::from_utf8(&value)
                .ok()
                .map(|path| jj_lib::file_util::expand_home_path(path, home_dir.as_deref()))
        })
        .or_else(|| {
            let base = std::env::var_os("XDG_CONFIG_HOME")
                .map(std::path::PathBuf::from)
                .filter(|p| p.is_absolute())
                .or_else(|| std::env::home_dir().map(|home| home.join(".config")))?;
            Some(base.join("git").join("ignore"))
        });
    if let Some(path) = excludes_file {
        ignores = ignores.chain_with_file(RepoPath::root(), path)?;
    }
    ignores.chain_with_file(
        RepoPath::root(),
        git_backend.git_repo_path().join("info").join("exclude"),
    )
}

/// Shared by create and rename. jj itself accepts almost any string as a
/// bookmark name, but names with whitespace or remote/revset syntax could
/// not be typed back into the CLI or exported as git refs; refusing them
/// up front beats a confusing failure later.
fn validate_bookmark_name(name: &str) -> Result<(), BackendError> {
    if name.is_empty() {
        return Err(BackendError::MutationFailed(
            "bookmark name cannot be empty".into(),
        ));
    }
    if name.chars().any(char::is_whitespace) || name.contains('@') || name.contains(':') {
        return Err(BackendError::MutationFailed(format!(
            "\u{201c}{name}\u{201d} is not a usable bookmark name \
             (no spaces, \u{201c}@\u{201d}, or \u{201c}:\u{201d})"
        )));
    }
    Ok(())
}

/// The `name@remote` symbol remote-bookmark mutations act on, validated:
/// jj's hidden colocated `git` remote refuses, and the remote bookmark
/// must exist in the view (which is what the fetch left there — an unknown
/// symbol is a stale plan).
fn validated_remote_symbol<'a>(
    repo: &dyn Repo,
    name: &'a str,
    remote: &'a str,
) -> Result<RemoteRefSymbol<'a>, BackendError> {
    if RemoteName::new(remote) == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
        return Err(BackendError::MutationFailed(
            "the \u{201c}git\u{201d} remote is jj's internal name for the backing \
             git repository"
                .to_owned(),
        ));
    }
    let symbol = RemoteRefSymbol {
        name: RefName::new(name),
        remote: RemoteName::new(remote),
    };
    if repo.view().get_remote_bookmark(symbol).target.is_absent() {
        return Err(BackendError::MutationFailed(format!(
            "there is no remote bookmark {name}@{remote}"
        )));
    }
    Ok(symbol)
}

/// CLI parity for which remotes plain `jj git fetch` and `jj git push` use:
/// the `git.fetch` or `git.push` setting (`key`) as a list or single string
/// (entries parse as string patterns, glob by default), else the repo's sole
/// remote, else literally "origin".
fn default_remotes(
    settings: &UserSettings,
    key: &'static str,
    all_remotes: &[jj_lib::ref_name::RemoteNameBuf],
) -> Result<StringExpression, BackendError> {
    if let Ok(names) = settings.get::<Vec<String>>(key) {
        return parse_name_patterns(&names, key);
    }
    match settings.get_string(key) {
        Ok(name) => return parse_name_patterns(std::slice::from_ref(&name), key),
        Err(ConfigGetError::NotFound { .. }) => {}
        Err(err) => return Err(BackendError::ConfigInvalid(format!("{key}: {err}"))),
    }
    if let [only] = all_remotes {
        return Ok(StringExpression::exact(only.as_str()));
    }
    Ok(StringExpression::exact("origin"))
}

/// Union of string patterns, the CLI's `parse_union_name_patterns`: each
/// text parses with the revset string-expression syntax (`glob:` by
/// default, `exact:`/negation supported).
fn parse_name_patterns(texts: &[String], key: &str) -> Result<StringExpression, BackendError> {
    let mut diagnostics = RevsetDiagnostics::new();
    let expressions = texts
        .iter()
        .map(|text| revset::parse_string_expression(&mut diagnostics, text))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|err| BackendError::ConfigInvalid(format!("{key}: {err}")))?;
    Ok(StringExpression::union_all(expressions))
}

/// The `remotes.<name>.fetch-bookmarks` / `fetch-tags` settings (jj ≥
/// 0.41's per-remote fetch selection), parsed with the CLI's string
/// expression syntax. The jj-lib we build against predates the typed
/// fields, so they are read straight from config.
fn remote_fetch_expression(
    settings: &UserSettings,
    remote: &RemoteName,
    key: &str,
) -> Result<Option<StringExpression>, BackendError> {
    let text = match settings.get_string(["remotes", remote.as_str(), key]) {
        Ok(text) => text,
        Err(ConfigGetError::NotFound { .. }) => return Ok(None),
        Err(err) => {
            return Err(BackendError::ConfigInvalid(format!(
                "remotes.{}.{key}: {err}",
                remote.as_str()
            )))
        }
    };
    let mut diagnostics = RevsetDiagnostics::new();
    revset::parse_string_expression(&mut diagnostics, &text)
        .map(Some)
        .map_err(|err| {
            BackendError::ConfigInvalid(format!("remotes.{}.{key}: {err}", remote.as_str()))
        })
}

/// `jj git push`'s commit checks as of jj 0.48: every commit the push would
/// put on the remote must have a description, an author and committer, and
/// no conflicts, immutable commits included. Only commits the remote has
/// already, under one of its bookmarks or tags as last fetched, are skipped.
/// Wordings match the CLI's "Won't push commit … since it …".
fn check_commits_ready_to_push(
    workspace: &Workspace,
    repo: &dyn Repo,
    remote: &RemoteName,
    updates: &[(&str, MergeDiff<Option<CommitId>>)],
) -> Result<(), BackendError> {
    let new_heads: Vec<CommitId> = updates
        .iter()
        .filter_map(|(_, update)| update.after.clone())
        .collect();
    if new_heads.is_empty() {
        return Ok(()); // pure deletions put nothing new on the remote
    }
    let view = repo.view();
    let old_heads: Vec<CommitId> = view
        .remote_bookmarks(remote)
        .chain(view.remote_tags(remote))
        .flat_map(|(_, remote_ref)| remote_ref.target.present_adds())
        .cloned()
        .collect();
    let expr = RevsetExpression::commits(old_heads)
        .union(&RevsetExpression::root())
        .range(&RevsetExpression::commits(new_heads));
    // A public tip can still expose a private ancestor. Check the full
    // outgoing range before sending any of the requested bookmarks.
    const PRIVATE: &str = "git.private-commits";
    match workspace.settings().get_string(PRIVATE) {
        Ok(text) => {
            let private = resolve_revset_text(workspace, repo, &text)
                .map_err(|err| BackendError::ConfigInvalid(format!("{PRIVATE}: {err}")))?;
            if let Some(id) = collect_revset(expr.intersection(&private), repo, 1)?.first() {
                return Err(BackendError::MutationFailed(format!(
                    "Won't push commit {} since it is private ({PRIVATE})",
                    &id.hex()[..12]
                )));
            }
        }
        Err(ConfigGetError::NotFound { .. }) => {}
        Err(err) => return Err(BackendError::ConfigInvalid(format!("{PRIVATE}: {err}"))),
    }
    let revset = expr.evaluate(repo).map_err(snapshot_err)?;
    for commit_id in revset.iter_blocking() {
        let commit_id = commit_id.map_err(snapshot_err)?;
        let commit = repo.store().get_commit(&commit_id).map_err(snapshot_err)?;
        let reason = if commit.description().trim().is_empty() {
            "it has no description"
        } else if commit.author().name.is_empty()
            || commit.author().email.is_empty()
            || commit.committer().name.is_empty()
            || commit.committer().email.is_empty()
        {
            "it has no author and/or committer set"
        } else if commit.has_conflict() {
            "it has conflicts"
        } else {
            continue;
        };
        return Err(BackendError::MutationFailed(format!(
            "Won't push commit {} since {reason}",
            &commit.id().hex()[..12]
        )));
    }
    Ok(())
}

/// "refs/heads/feature" → "feature", for reporting push results by the
/// bookmark name the user knows.
fn bookmark_of_git_ref(qualified: &str) -> String {
    qualified
        .strip_prefix("refs/heads/")
        .unwrap_or(qualified)
        .to_owned()
}

/// A push that was refused, in part or in whole.
///
/// `moved` is the force-with-lease refusal: the remote no longer sits
/// where the last fetch recorded it, so pushing would overwrite someone
/// else's move. `turned_down` is the remote's own refusal, each with the
/// reason it gave: a protected branch, a hook, a rule against rewriting.
/// There the branch is where the last fetch saw it and nobody pushed to
/// it, and saying it moved would send the user to look for commits that
/// do not exist.
fn push_refused_error(
    moved: &[String],
    turned_down: &[(String, Option<String>)],
    remote_name: &str,
    pushed: Option<&[String]>,
) -> BackendError {
    let mut told: Vec<String> = Vec::new();
    if !moved.is_empty() {
        told.push(format!(
            "{} moved on the remote since the last fetch; fetch, reconcile, and push again",
            moved.join(", ")
        ));
    }
    if !turned_down.is_empty() {
        let listed: Vec<String> = turned_down
            .iter()
            .map(|(name, reason)| match reason.as_deref().map(str::trim) {
                Some(reason) if !reason.is_empty() => format!("{name} ({reason})"),
                _ => name.clone(),
            })
            .collect();
        told.push(format!(
            "{remote_name} turned down the push of {}: that is a rule or a hook there, the \
             branch is where the last fetch saw it, and fetching again changes nothing",
            listed.join(", ")
        ));
    }
    let told = told.join(". ");
    let message = match pushed {
        Some(pushed) if !pushed.is_empty() => {
            format!("Pushed {} to {remote_name}, but {told}", pushed.join(", "))
        }
        _ => told,
    };
    BackendError::MutationFailed(message)
}

/// Push progress has no terminal to stream to; sideband messages (which can
/// include credential-helper chatter) go to the log.
struct QuietGitCallback;

impl GitSubprocessCallback for QuietGitCallback {
    fn needs_progress(&self) -> bool {
        false
    }

    fn progress(&mut self, _progress: &GitProgress) -> std::io::Result<()> {
        Ok(())
    }

    fn local_sideband(
        &mut self,
        message: &[u8],
        _term: Option<GitSidebandLineTerminator>,
    ) -> std::io::Result<()> {
        tracing::debug!(message = %String::from_utf8_lossy(message), "git push");
        Ok(())
    }

    fn remote_sideband(
        &mut self,
        message: &[u8],
        _term: Option<GitSidebandLineTerminator>,
    ) -> std::io::Result<()> {
        tracing::debug!(message = %String::from_utf8_lossy(message), "git push (remote)");
        Ok(())
    }
}

/// Run one git subcommand against the repo's backing git store, built the
/// way jj-lib's own subprocess layer builds its commands (same executable
/// setting, `LC_ALL=C` for parseable output, fsmonitor and submodule
/// recursion forced off). Answers stdout; a failed run answers the trimmed
/// stderr. Only for the operations jj-lib's fetch/push engines cannot
/// express — today that is fetching a PR's `refs/pull/N/head`.
fn run_git(
    options: &git::GitSubprocessOptions,
    git_dir: &Path,
    args: &[&str],
) -> Result<String, String> {
    let mut cmd = std::process::Command::new(&options.executable_path);
    cmd.args(["-c", "core.fsmonitor=false", "-c", "submodule.recurse=false"])
        .arg("--git-dir")
        .arg(git_dir)
        .args(args)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null());
    cmd.envs(&options.environment);
    let output = cmd
        .output()
        .map_err(|err| format!("could not run git ({}): {err}", options.executable_path.display()))?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

/// Copy/rename records from each parent to this commit, so a moved file
/// diffs source-against-target (like `jj diff`) instead of bloating into
/// a full remove + add pair.
fn change_copy_records(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    paths: Option<&[RepoPathBuf]>,
) -> Result<CopyRecords, BackendError> {
    let mut records = CopyRecords::default();
    for parent_id in commit.parent_ids() {
        let stream = repo
            .store()
            .get_copy_records(paths, parent_id, commit.id())
            .map_err(snapshot_err)?;
        let collected: Vec<_> = pollster::block_on(stream.collect());
        let collected: Vec<_> = collected.into_iter().collect::<Result<_, _>>().map_err(snapshot_err)?;
        records.add_records(collected);
    }
    Ok(records)
}

/// Status (and rename/copy source) for one entry of a copy-aware diff
/// stream. `before` is the source side for renames and copies, so absence
/// checks still classify adds and removes correctly.
fn entry_status(
    path: &CopiesTreeDiffEntryPath,
    before_absent: bool,
    after_absent: bool,
) -> (FileStatus, Option<String>) {
    if before_absent {
        return (FileStatus::Added, None);
    }
    if after_absent {
        return (FileStatus::Removed, None);
    }
    match &path.source {
        Some((source, operation)) => {
            let status = match operation {
                CopyOperation::Rename => FileStatus::Renamed,
                CopyOperation::Copy => FileStatus::Copied,
            };
            (status, Some(source.as_internal_file_string().to_owned()))
        }
        None => (FileStatus::Modified, None),
    }
}

/// Distinguish two destinations taking edits from the same file. Coordinates
/// refer to the original (left) side, shared by every partial tree.
fn absorb_lines(base: &MergedTree, tree: &MergedTree, name: &str) -> Option<String> {
    let path = RepoPath::from_internal_string(name).ok()?;
    let read = |tree: &MergedTree| {
        let value = tree.path_value(path).block_on().ok()?;
        let (_, bytes) = split_file_side(tree, path, value).block_on().ok()?;
        (bytes.len() <= MAX_DIFF_FILE_BYTES && !bytes.contains(&0)).then_some(bytes)
    };
    let (old, new) = (read(base)?, read(tree)?);
    let mut line = 1;
    let mut labels = Vec::new();
    for part in ContentDiff::by_line([&old, &new]).hunks() {
        let n = part.contents[0].split_inclusive(|b| *b == b'\n').count();
        if part.kind == DiffHunkKind::Different {
            if labels.len() == 3 {
                labels.push("…".to_owned());
                break;
            }
            labels.push(match n {
                0 => format!("before L{line}"),
                1 => format!("L{line}"),
                _ => format!("L{line}–{}", line + n - 1),
            });
        }
        line += n;
    }
    (!labels.is_empty()).then(|| format!(" ({})", labels.join(", ")))
}

fn plan_absorb(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    commit: Commit,
    change_id: &str,
) -> Result<(AbsorbSource, SelectedTrees), BackendError> {
    check_mutable(workspace, repo.as_ref(), &commit, change_id)?;

    // Destinations: the source's mutable ancestors — the CLI's default
    // (`mutable() & ::<source>-`). The file annotation decides which
    // of them each hunk actually lands in.
    let immutable_heads = immutable_heads_expression(workspace, repo.as_ref())?;
    let immutable = immutable_heads.union(&RevsetExpression::root()).ancestors();
    let this = RevsetExpression::commits(vec![commit.id().clone()]);
    let destinations = this.ancestors().minus(&immutable).minus(&this);
    let source = pollster::block_on(AbsorbSource::from_commit(repo.as_ref(), commit))
        .map_err(snapshot_err)?;
    let selected = pollster::block_on(split_hunks_to_trees(
        repo.as_ref(),
        &source,
        &destinations,
        &EverythingMatcher,
    ))
    .map_err(mutation_err)?;
    if selected.target_commits.is_empty() {
        return Err(BackendError::MutationFailed(format!(
            "nothing in {change_id} could be absorbed — no mutable ancestor's diff \
             touches the same lines"
        )));
    }

    Ok((source, selected))
}

fn build_change_detail(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
) -> Result<ChangeDetail, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let commit = resolve_change_commit(repo, change_id)?;

    let parent_tree =
        pollster::block_on(commit.parent_tree(repo_ref.index())).map_err(snapshot_err)?;
    let tree = commit.tree();
    let copy_records = change_copy_records(repo, &commit, None)?;
    let mut stream = parent_tree.diff_with_copies(&tree, &EverythingMatcher, &copy_records);

    let mut files = Vec::new();
    let mut diffed_paths: Vec<RepoPathBuf> = Vec::new();
    let mut truncated = false;
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            if files.len() >= MAX_CHANGED_FILES {
                truncated = true;
                break;
            }
            let values = entry.values.map_err(snapshot_err)?;
            let (status, renamed_from) = entry_status(
                &entry.path,
                values.before.is_absent(),
                values.after.is_absent(),
            );
            diffed_paths.push(entry.path.target().to_owned());
            files.push(ChangedFile {
                path: entry.path.target().as_internal_file_string().to_owned(),
                status,
                renamed_from,
                has_conflict: !values.after.is_resolved(),
            });
        }
        Ok::<_, BackendError>(())
    })?;

    // Conflicted paths the parent-relative diff never mentions (inherited
    // or merge-created conflicts) still belong in the list — the same
    // appending `diff_trees` performs, so the file tree and the diff cards
    // agree on what a conflicted change shows.
    let diffed: HashSet<RepoPathBuf> = diffed_paths.iter().cloned().collect();
    let mut extra: Vec<(RepoPathBuf, ChangedFile)> = Vec::new();
    for (path, value) in blocking_iter(tree.conflicts()) {
        let value = value.map_err(snapshot_err)?;
        if diffed.contains(&path) || !file_only_conflict(&value) {
            continue;
        }
        if files.len() + extra.len() >= MAX_CHANGED_FILES {
            truncated = true;
            break;
        }
        let file = ChangedFile {
            path: path.as_internal_file_string().to_owned(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: true,
        };
        extra.push((path, file));
    }
    let files = merge_by_path(files, &diffed_paths, extra);
    if truncated {
        tracing::warn!(change_id, limit = MAX_CHANGED_FILES, "changed-file list truncated");
    }

    Ok(ChangeDetail {
        id: change_id.to_owned(),
        files,
        truncated,
    })
}

fn build_change_diff(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
    mode: LineCompareMode,
) -> Result<ChangeDiff, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let commit = resolve_change_commit(repo, change_id)?;
    let parent_tree =
        pollster::block_on(commit.parent_tree(repo_ref.index())).map_err(snapshot_err)?;
    let copy_records = change_copy_records(repo, &commit, None)?;
    diff_trees(
        repo,
        change_id.to_owned(),
        None,
        parent_tree,
        commit.tree(),
        copy_records,
        mode,
    )
}

enum Comparison {
    Trees,
    Edits,
    Workbench,
}

fn build_compare_diff(
    repo: &Arc<ReadonlyRepo>,
    from_change_id: &str,
    to_change_id: &str,
    mode: LineCompareMode,
    comparison: Comparison,
) -> Result<ChangeDiff, BackendError> {
    let from = resolve_change_commit(repo, from_change_id)?;
    let to = resolve_change_commit(repo, to_change_id)?;
    let edits = match comparison {
        Comparison::Trees => false,
        Comparison::Edits => true,
        Comparison::Workbench => from.change_id() == to.change_id(),
    };
    let mut copy_records = CopyRecords::default();
    let before = if edits && from.parent_ids() != to.parent_ids() {
        // The old commit's copy records include changes to the base. They
        // do not describe this synthetic tree.
        pollster::block_on(rebase_to_dest_parent(repo.index(), &[from], &to))
            .map_err(snapshot_err)?
    } else {
        let stream = repo
            .store()
            .get_copy_records(None, from.id(), to.id())
            .map_err(snapshot_err)?;
        let records: Vec<_> = pollster::block_on(stream.collect());
        copy_records.add_records(
            records
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .map_err(snapshot_err)?,
        );
        from.tree()
    };
    diff_trees(
        repo,
        to_change_id.to_owned(),
        Some(from_change_id.to_owned()),
        before,
        to.tree(),
        copy_records,
        mode,
    )
}

/// `jj evolog`: the change's current commit followed by the predecessors
/// it was rewritten from, newest first, each annotated with the operation
/// that recorded it when the op walk still knows it (entries reconstructed
/// from legacy commit metadata carry no operation).
fn build_change_evolog(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
) -> Result<ChangeEvolog, BackendError> {
    let commit = resolve_change_commit(repo, change_id)?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in blocking_iter(evolution::walk_predecessors(repo, std::slice::from_ref(commit.id()))) {
        if entries.len() >= MAX_EVOLOG_ENTRIES {
            truncated = true;
            break;
        }
        let entry = entry.map_err(snapshot_err)?;
        let (op_id, op_description, op_timestamp) = match &entry.operation {
            Some(op) => {
                let metadata = op.metadata();
                (
                    Some(short_operation_id(op.id())),
                    Some(metadata.description.clone()),
                    Some(format_timestamp(&metadata.time.end)),
                )
            }
            None => (None, None, None),
        };
        entries.push(EvologEntry {
            commit_id: short_commit_id(repo.as_ref(), entry.commit.id()),
            description: entry.commit.description().trim().to_owned(),
            author: author_display(&entry.commit),
            timestamp: format_timestamp(&entry.commit.committer().timestamp),
            op_id,
            op_description,
            op_timestamp,
        });
    }
    Ok(ChangeEvolog {
        id: change_id.to_owned(),
        entries,
        truncated,
    })
}

/// `jj file annotate`: which change introduced each line of one file as it
/// stands in `change_id`'s tree. The attribution walk (jj-lib's annotator)
/// runs over the whole visible graph, so every line resolves to a visible
/// commit — addressed like `GraphNode::id` so the pane can jump to it.
/// Refusals are curated for a GUI pane rather than CLI parity: binary and
/// oversized files have nothing line-shaped to attribute, and a conflicted
/// file is refused instead of annotating materialized conflict markers the
/// diff surface never shows (the CLI does the latter).
fn build_file_annotation(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
    file_path: &str,
) -> Result<FileAnnotation, BackendError> {
    let commit = resolve_change_commit(repo, change_id)?;
    let repo_path = RepoPath::from_internal_string(file_path).map_err(|err| {
        BackendError::SnapshotFailed(format!("not a valid repository path: {err}"))
    })?;
    let tree = commit.tree();
    let value = pollster::block_on(tree.path_value(repo_path)).map_err(snapshot_err)?;
    let materialized = pollster::block_on(jj_lib::conflicts::materialize_tree_value(
        repo.store(),
        repo_path,
        value,
        tree.labels(),
    ))
    .map_err(snapshot_err)?;
    let mut file = match materialized {
        MaterializedTreeValue::File(file) => file,
        MaterializedTreeValue::Absent => {
            return Err(BackendError::SnapshotFailed(format!(
                "{file_path} does not exist in {change_id}"
            )))
        }
        MaterializedTreeValue::FileConflict(_) | MaterializedTreeValue::OtherConflict { .. } => {
            return Err(BackendError::SnapshotFailed(format!(
                "{file_path} is conflicted in {change_id}; conflict markers have no \
                 single origin — resolve the conflict before annotating"
            )))
        }
        _ => {
            return Err(BackendError::SnapshotFailed(format!(
                "{file_path} is not a regular file in {change_id}"
            )))
        }
    };
    let content = pollster::block_on(file.read_all(repo_path)).map_err(snapshot_err)?;
    if content.contains(&0) {
        return Err(BackendError::SnapshotFailed(format!(
            "{file_path} is binary; there are no lines to annotate"
        )));
    }
    if content.len() > MAX_DIFF_FILE_BYTES {
        return Err(BackendError::SnapshotFailed(format!(
            "{file_path} is too large to annotate"
        )));
    }

    let mut annotator = FileAnnotator::with_file_content(&commit, repo_path, content);
    let domain: Arc<ResolvedRevsetExpression> = RevsetExpression::visible_heads().ancestors();
    pollster::block_on(annotator.compute(repo.as_ref(), &domain)).map_err(snapshot_err)?;
    let annotation = annotator.to_annotation();

    let mut origin_index: HashMap<CommitId, u32> = HashMap::new();
    let mut origins: Vec<AnnotateOrigin> = Vec::new();
    let mut lines: Vec<AnnotateLine> = Vec::new();
    let mut truncated = false;
    for (origin, line) in annotation.line_origins() {
        if lines.len() >= MAX_ANNOTATE_LINES {
            truncated = true;
            break;
        }
        // Ok: introduced within the domain. Err: the walk stopped at this
        // commit — unreachable with the whole visible graph as the domain,
        // but attributing to the boundary commit is still the honest answer.
        let commit_id = match origin {
            Ok(origin) => origin.commit.id(),
            Err(origin) => origin.commit.id(),
        };
        let index = match origin_index.get(commit_id) {
            Some(index) => *index,
            None => {
                let origin_commit =
                    repo.store().get_commit(commit_id).map_err(snapshot_err)?;
                let index = origins.len() as u32;
                origins.push(AnnotateOrigin {
                    id: node_id(repo.as_ref(), &origin_commit),
                    change_id: short_change_id(repo.as_ref(), &origin_commit),
                    commit_id: short_commit_id(repo.as_ref(), origin_commit.id()),
                    summary: origin_commit
                        .description()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                    author: author_display(&origin_commit),
                    timestamp: format_timestamp(&origin_commit.committer().timestamp),
                });
                origin_index.insert(commit_id.clone(), index);
                index
            }
        };
        // Like `content_lines`: the trailing newline is line shape, not
        // line content ('\r' stays, matching the diff surface).
        let raw: &[u8] = line.as_ref();
        let text = raw.strip_suffix(b"\n").unwrap_or(raw);
        lines.push(AnnotateLine {
            origin: index,
            text: String::from_utf8_lossy(text).into_owned(),
        });
    }
    Ok(FileAnnotation {
        id: change_id.to_owned(),
        path: file_path.to_owned(),
        origins,
        lines,
        truncated,
    })
}

/// The pickaxe (`jj log -S` semantics): walk visible history newest first
/// and report the changes where some file's occurrence count of `query`
/// differs between the two sides of the commit's parent diff — the changes
/// that introduced or removed the string, skipping ones that only moved it
/// within a file. A path containing the query also matches, so the same
/// walk answers "which change touched this file". Bounded three ways
/// (commits, hits, wall clock); the result reports how far it got.
fn build_history_search(
    repo: &Arc<ReadonlyRepo>,
    query: &str,
) -> Result<HistorySearch, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let needle: Vec<u8> = query.trim().bytes().map(|b| b.to_ascii_lowercase()).collect();
    let mut result = HistorySearch {
        query: query.to_owned(),
        hits: Vec::new(),
        scanned: 0,
        truncated: false,
    };
    if needle.is_empty() {
        return Ok(result);
    }

    // Conflicted files materialize with markers, same as the diff surface,
    // so a search finds what the reader of that diff would see.
    let materialize_options = ConflictMaterializeOptions {
        marker_style: ConflictMarkerStyle::Diff,
        marker_len: None,
        merge: repo.store().merge_options().clone(),
    };

    let expr: Arc<ResolvedRevsetExpression> = RevsetExpression::visible_heads().ancestors();
    let revset = expr.evaluate(repo_ref).map_err(snapshot_err)?;
    let deadline = std::time::Instant::now() + SEARCH_TIME_BUDGET;
    for id in revset.iter_blocking() {
        if result.scanned as usize >= MAX_SEARCH_COMMITS
            || result.hits.len() >= MAX_SEARCH_HITS
            || std::time::Instant::now() >= deadline
        {
            // The iterator still had this commit to offer, so the walk is
            // reporting a prefix of history, not all of it.
            result.truncated = true;
            break;
        }
        let id = id.map_err(snapshot_err)?;
        let commit = repo.store().get_commit(&id).map_err(snapshot_err)?;
        result.scanned += 1;
        let (hit, timed_out) =
            search_commit(repo, &commit, &needle, &materialize_options, deadline)?;
        if let Some(hit) = hit {
            result.hits.push(hit);
        }
        if timed_out {
            result.truncated = true;
            break;
        }
    }
    Ok(result)
}

/// One commit's part of the pickaxe: diff it against its parent tree(s)
/// (copy-aware, so a pure rename pairs up and nets out) and count the
/// needle on both sides of every entry. Answers the hit (if any) plus
/// whether the deadline expired mid-commit — a giant commit must not hold
/// the whole search past its budget.
fn search_commit(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    needle: &[u8],
    materialize_options: &ConflictMaterializeOptions,
    deadline: std::time::Instant,
) -> Result<(Option<SearchHit>, bool), BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let parent_tree =
        pollster::block_on(commit.parent_tree(repo_ref.index())).map_err(snapshot_err)?;
    let tree = commit.tree();
    let copy_records = change_copy_records(repo, commit, None)?;
    let tree_diff = parent_tree.diff_with_copies(&tree, &EverythingMatcher, &copy_records);
    let labels = MergeDiff::new(parent_tree.labels(), tree.labels());
    let mut stream = std::pin::pin!(materialized_diff_stream(repo.store(), tree_diff, labels));

    let mut files: Vec<SearchFileHit> = Vec::new();
    let mut more_files = 0u32;
    let mut examined = 0usize;
    let mut timed_out = false;
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            if examined >= MAX_CHANGED_FILES || std::time::Instant::now() >= deadline {
                timed_out = std::time::Instant::now() >= deadline;
                break;
            }
            examined += 1;
            let values = entry.values.map_err(snapshot_err)?;
            let path = entry.path.target().as_internal_file_string().to_owned();
            let path_match = count_occurrences_ci(path.as_bytes(), needle) > 0;
            let left = pollster::block_on(git_diff_part(entry.path.target(), values.before, materialize_options))
                .map_err(snapshot_err)?;
            let right = pollster::block_on(git_diff_part(entry.path.target(), values.after, materialize_options))
                .map_err(snapshot_err)?;
            // Binary and oversized files count by path only — like the diff
            // surface, their contents are not text to search.
            let countable = |part: &GitDiffPart| {
                !part.content.is_binary && part.content.contents.len() <= MAX_DIFF_FILE_BYTES
            };
            let (added, removed) = if countable(&left) && countable(&right) {
                (
                    count_occurrences_ci(right.content.contents.as_ref(), needle),
                    count_occurrences_ci(left.content.contents.as_ref(), needle),
                )
            } else {
                (0, 0)
            };
            if path_match || added != removed {
                if files.len() < MAX_SEARCH_FILES {
                    files.push(SearchFileHit {
                        path,
                        added,
                        removed,
                        path_match,
                    });
                } else {
                    more_files += 1;
                }
            }
        }
        Ok::<_, BackendError>(())
    })?;
    if files.is_empty() {
        return Ok((None, timed_out));
    }
    let hit = SearchHit {
        id: node_id(repo_ref, commit),
        change_id: short_change_id(repo_ref, commit),
        commit_id: short_commit_id(repo_ref, commit.id()),
        description: commit.description().trim().to_owned(),
        author: author_display(commit),
        timestamp: format_timestamp(&commit.committer().timestamp),
        files,
        more_files,
    };
    Ok((Some(hit), timed_out))
}

/// Non-overlapping occurrences of `needle` in `haystack`, matched with
/// ASCII case folded (the needle arrives pre-lowercased). Non-ASCII bytes
/// compare exactly, so a UTF-8 needle still matches its literal bytes.
fn count_occurrences_ci(haystack: &[u8], needle: &[u8]) -> u32 {
    if needle.is_empty() || haystack.len() < needle.len() {
        return 0;
    }
    let mut count = 0u32;
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        if haystack[i].to_ascii_lowercase() == needle[0]
            && haystack[i..i + needle.len()]
                .iter()
                .zip(needle)
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            count += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    count
}

/// Streams one tree-to-tree diff into renderable per-file content, under
/// the same file and line budgets regardless of which comparison asked.
fn diff_trees(
    repo: &Arc<ReadonlyRepo>,
    id: String,
    from: Option<String>,
    from_tree: jj_lib::merged_tree::MergedTree,
    to_tree: jj_lib::merged_tree::MergedTree,
    copy_records: CopyRecords,
    mode: LineCompareMode,
) -> Result<ChangeDiff, BackendError> {
    let tree_diff = from_tree.diff_with_copies(&to_tree, &EverythingMatcher, &copy_records);
    let labels = MergeDiff::new(from_tree.labels(), to_tree.labels());

    // Conflicted files materialize with jj's standard markers so the diff
    // shows what the CLI user would see in the working copy.
    let materialize_options = ConflictMaterializeOptions {
        marker_style: ConflictMarkerStyle::Diff,
        marker_len: None,
        merge: repo.store().merge_options().clone(),
    };

    let mut stream = std::pin::pin!(materialized_diff_stream(
        repo.store(),
        tree_diff,
        labels
    ));

    let mut files = Vec::new();
    let mut diffed_paths: Vec<RepoPathBuf> = Vec::new();
    let mut truncated = false;
    let mut budget = DiffBudget {
        lines: MAX_DIFF_TOTAL_LINES,
        images: MAX_IMAGE_TOTAL_BYTES,
        context: 4 << 20,
    };
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            if files.len() >= MAX_CHANGED_FILES {
                truncated = true;
                break;
            }
            let values = entry.values.map_err(snapshot_err)?;
            let (status, renamed_from) = entry_status(
                &entry.path,
                values.before.is_absent(),
                values.after.is_absent(),
            );
            let has_conflict = matches!(
                values.after,
                MaterializedTreeValue::FileConflict(_) | MaterializedTreeValue::OtherConflict { .. }
            );
            let path = entry.path.target();
            let content = if budget.lines <= 0 {
                FileDiffContent::Omitted
            } else {
                file_diff_content(
                    path,
                    renamed_from.as_deref(),
                    values,
                    &materialize_options,
                    mode,
                    &mut budget,
                )?
            };
            diffed_paths.push(path.to_owned());
            files.push(FileDiff {
                path: path.as_internal_file_string().to_owned(),
                status,
                renamed_from,
                has_conflict,
                content,
            });
        }
        Ok::<_, BackendError>(())
    })?;

    // Conflicted paths the tree diff never mentions — a conflict inherited
    // from the parent, or a merge change whose auto-merge IS the conflict
    // (both trees hold the identical conflicted entry) — still need to be
    // seen: append them so opening a conflicted change always shows its
    // conflicts. Non-file conflicts (symlinks, deleted directories) stay
    // inbox-only, like the resolve verbs refuse them.
    let diffed: HashSet<RepoPathBuf> = diffed_paths.iter().cloned().collect();
    let mut extra: Vec<(RepoPathBuf, FileDiff)> = Vec::new();
    for (path, value) in blocking_iter(to_tree.conflicts()) {
        let value = value.map_err(snapshot_err)?;
        if diffed.contains(&path) || !file_only_conflict(&value) {
            continue;
        }
        if files.len() + extra.len() >= MAX_CHANGED_FILES {
            truncated = true;
            break;
        }
        let content = if budget.lines <= 0 {
            FileDiffContent::Omitted
        } else {
            let Some(file) = pollster::block_on(try_materialize_file_conflict_value(
                repo.store(),
                &path,
                &value,
                to_tree.labels(),
            ))
            .map_err(snapshot_err)?
            else {
                continue;
            };
            conflict_diff_content(&file, &materialize_options, &mut budget)
                .unwrap_or_else(|| unrenderable_conflict_content(&file))
        };
        let file = FileDiff {
            path: path.as_internal_file_string().to_owned(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: true,
            content,
        };
        extra.push((path, file));
    }
    let files = merge_by_path(files, &diffed_paths, extra);
    if truncated {
        tracing::warn!(change_id = id, limit = MAX_CHANGED_FILES, "diff file list truncated");
    }

    Ok(ChangeDiff {
        id,
        from,
        files,
        truncated,
    })
}

/// MIME type for paths whose extension marks an image the diff shows
/// inline; None for everything else.
fn image_mime(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path).extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "avif" => Some("image/avif"),
        "tif" | "tiff" => Some("image/tiff"),
        "heic" => Some("image/heic"),
        _ => None,
    }
}

/// One side of an image comparison: metadata always, bytes inlined while
/// they fit the per-side cap and the change-wide budget. None for an
/// absent side (added/removed file).
fn image_side(part: &GitDiffPart, mime: &str, image_budget: &mut usize) -> Option<ImageContent> {
    part.mode?;
    let bytes: &[u8] = part.content.contents.as_ref();
    let inline = bytes.len() <= MAX_IMAGE_INLINE_BYTES && bytes.len() <= *image_budget;
    if inline {
        *image_budget -= bytes.len();
    }
    Some(ImageContent {
        mime: mime.to_owned(),
        size: bytes.len() as u64,
        data: inline.then(|| base64::engine::general_purpose::STANDARD.encode(bytes)),
    })
}

/// Bound cached hidden text separately from rendered lines. A large
/// change can exhaust this without costing later files their visible hunks.
struct DiffBudget {
    lines: isize,
    images: usize,
    context: usize,
}

impl DiffBudget {
    fn keep(&mut self, text: String) -> String {
        if text.len() > self.context {
            return String::new();
        }
        self.context -= text.len();
        text
    }
}

/// Diff one file's materialized sides into renderable content, charging
/// emitted lines against the change-wide budget.
fn file_diff_content(
    path: &RepoPath,
    renamed_from: Option<&str>,
    values: MergeDiff<MaterializedTreeValue>,
    options: &ConflictMaterializeOptions,
    mode: LineCompareMode,
    budget: &mut DiffBudget,
) -> Result<FileDiffContent, BackendError> {
    // A conflicted new side renders as its merge structure so the resolve
    // verbs' choice is informed; binary or oversized conflicts keep the
    // marker-text pipeline below, like any other content.
    if let MaterializedTreeValue::FileConflict(conflict) = &values.after {
        if let Some(content) = conflict_diff_content(conflict, options, budget) {
            return Ok(content);
        }
    }
    let left = pollster::block_on(git_diff_part(path, values.before, options)).map_err(snapshot_err)?;
    let right = pollster::block_on(git_diff_part(path, values.after, options)).map_err(snapshot_err)?;
    if left.content.is_binary || right.content.is_binary {
        // Compare as pictures when every present side sits at an image
        // path. Gated on binary content so image-named text (an LFS
        // pointer, say) still diffs as the text it is; each side's MIME
        // follows its own path, so a rename across formats keeps both
        // previews honest.
        let old_mime = image_mime(renamed_from.unwrap_or(path.as_internal_file_string()));
        let new_mime = image_mime(path.as_internal_file_string());
        let old_ok = left.mode.is_none() || old_mime.is_some();
        let new_ok = right.mode.is_none() || new_mime.is_some();
        if old_ok && new_ok {
            return Ok(FileDiffContent::Image {
                old: old_mime.and_then(|mime| image_side(&left, mime, &mut budget.images)),
                new: new_mime.and_then(|mime| image_side(&right, mime, &mut budget.images)),
            });
        }
        return Ok(FileDiffContent::Binary {
            old_size: left.mode.map(|_| left.content.contents.len() as u64),
            new_size: right.mode.map(|_| right.content.contents.len() as u64),
        });
    }
    if left.content.contents.len() > MAX_DIFF_FILE_BYTES
        || right.content.contents.len() > MAX_DIFF_FILE_BYTES
    {
        return Ok(FileDiffContent::TooLarge);
    }

    let raw_hunks = line_hunks(&left.content.contents, &right.content.contents, mode);

    // Hunk labels come from the side that still has content: the new
    // side, except for deletions.
    let family = crate::funcname::FuncFamily::of(path.as_internal_file_string());
    let label_old_side =
        right.content.contents.is_empty() && !left.content.contents.is_empty();
    let label_lines: Vec<&[u8]> = if family.is_some() {
        let side: &[u8] = if label_old_side {
            left.content.contents.as_ref()
        } else {
            right.content.contents.as_ref()
        };
        side.split(|&b| b == b'\n').collect()
    } else {
        Vec::new()
    };

    let mut hunks = Vec::new();
    let mut hunks_truncated = false;
    let mut previous_start = 0;
    let mut context = None;
    for hunk in &raw_hunks {
        if budget.lines <= 0 {
            hunks_truncated = true;
            break;
        }
        // A single hunk can dwarf the remaining budget (one giant rewrite);
        // trim its tail rather than letting it overshoot the change-wide
        // cap by thousands of lines. Numbering survives a tail trim.
        let take = (budget.lines as usize).min(hunk.lines.len());
        if take < hunk.lines.len() {
            hunks_truncated = true;
        }
        budget.lines -= take as isize;
        if let Some(family) = family {
            let start = if label_old_side {
                hunk.left_line_range.start
            } else {
                hunk.right_line_range.start
            };
            // Hunk starts are ordered on either side. If there is no new
            // declaration between them, the previous hunk's label still applies.
            if let Some(label) = crate::funcname::enclosing_symbol(
                &label_lines[previous_start..],
                start - previous_start,
                family,
            ) {
                context = Some(label);
            }
            previous_start = start;
        }
        let lines: Vec<_> = hunk
            .lines
            .iter()
            .take(take)
            .map(|&(kind, bytes)| {
                let text = bytes.strip_suffix(b"\n").unwrap_or(bytes);
                (kind, String::from_utf8_lossy(text).into_owned())
            })
            .collect();
        hunks.push(DiffHunk {
            old_start: hunk.left_line_range.start as u32 + 1,
            new_start: hunk.right_line_range.start as u32 + 1,
            context: context.clone(),
            lines: crate::intraline::refine_lines(&lines),
        });
    }
    let mut gaps = Vec::new();
    if !hunks_truncated && !hunks.is_empty() && budget.context > 0 {
        let mut lines = right.content.contents.split_inclusive(|b| *b == b'\n');
        let mut cursor = 0;
        for hunk in &raw_hunks {
            let range = &hunk.right_line_range;
            let hidden = lines.by_ref().take(range.start - cursor);
            gaps.push(budget.keep(hidden.map(String::from_utf8_lossy).collect()));
            if !range.is_empty() {
                lines.nth(range.len() - 1);
            }
            cursor = range.end;
        }
        gaps.push(budget.keep(lines.map(String::from_utf8_lossy).collect()));
        if gaps.iter().all(String::is_empty) {
            gaps.clear();
        }
    }
    Ok(FileDiffContent::Text {
        gaps,
        hunks,
        truncated: hunks_truncated,
    })
}

/// One conflicted file value as its merge structure: resolved runs
/// interleaved with conflict regions, every side of a region shown as its
/// diff from the merge base — jj's diff-style marker semantics made
/// structural. None when the structure cannot speak for the file (a
/// binary or oversized side, or contents that merge cleanly — an
/// executable-bit-only conflict); those keep the marker-text pipeline.
fn conflict_diff_content(
    file: &MaterializedFileConflictValue,
    options: &ConflictMaterializeOptions,
    budget: &mut DiffBudget,
) -> Option<FileDiffContent> {
    if file
        .contents
        .iter()
        .any(|side| side.len() > MAX_DIFF_FILE_BYTES || side.contains(&0u8))
    {
        return None;
    }
    let jj_lib::files::MergeResult::Conflict(hunks) =
        jj_lib::files::merge_hunks(&file.contents, &options.merge)
    else {
        return None;
    };

    // Raw sections first: resolved runs at full length, regions with every
    // side diffed from its base. A region pairs side i with base i while
    // bases last (jj's own marker pairing), so the 2-sided case — the one
    // the take verbs act on — reads both sides against the one base.
    let mut sections = Vec::new();
    for hunk in &hunks {
        if let Some(content) = hunk.as_resolved() {
            let lines: Vec<DiffLine> = content_lines(content)
                .into_iter()
                .map(|text| DiffLine {
                    kind: DiffLineKind::Context,
                    segments: vec![DiffSegment { text, changed: false }],
                    pair: None,
                })
                .collect();
            if !lines.is_empty() {
                sections.push(ConflictSection::Resolved { lines });
            }
        } else {
            let bases: Vec<_> = hunk.removes().collect();
            let sides = hunk
                .adds()
                .enumerate()
                .map(|(index, side)| {
                    let base = bases[index.min(bases.len() - 1)];
                    let mut lines: Vec<(DiffLineKind, String)> = Vec::new();
                    for part in ContentDiff::by_line([base, side]).hunks() {
                        match part.kind {
                            DiffHunkKind::Matching => {
                                for text in content_lines(&part.contents[0]) {
                                    lines.push((DiffLineKind::Context, text));
                                }
                            }
                            DiffHunkKind::Different => {
                                for text in content_lines(&part.contents[0]) {
                                    lines.push((DiffLineKind::Removed, text));
                                }
                                for text in content_lines(&part.contents[1]) {
                                    lines.push((DiffLineKind::Added, text));
                                }
                            }
                        }
                    }
                    ConflictSideDiff {
                        label: file.labels.get_add(index).map(str::to_owned),
                        lines: crate::intraline::refine_lines(&lines),
                    }
                })
                .collect();
            sections.push(ConflictSection::Region { sides });
        }
    }
    let sections = trim_resolved_sections(sections, budget);

    // Charge rendered line rows against the change-wide budget, dropping
    // whole sections once it runs out — a region is never cut mid-side,
    // so one giant region can overshoot like one giant hunk does.
    let mut kept = Vec::new();
    let mut truncated = false;
    for section in sections {
        if budget.lines <= 0 {
            truncated = true;
            break;
        }
        let cost = match &section {
            ConflictSection::Resolved { lines } => lines.len(),
            ConflictSection::Elided { .. } => 0,
            ConflictSection::Region { sides } => sides.iter().map(|s| s.lines.len()).sum(),
        };
        budget.lines -= cost as isize;
        kept.push(section);
    }
    Some(FileDiffContent::Conflict {
        revision: (!truncated)
            .then(|| conflicts::revision(file, &options.merge))
            .flatten(),
        sections: kept,
        truncated,
    })
}

/// Lines of one side's byte content; the empty piece a trailing newline
/// leaves behind is not a line.
fn content_lines(content: &[u8]) -> Vec<String> {
    if content.is_empty() {
        return Vec::new();
    }
    let mut lines: Vec<String> = content
        .split(|&b| b == b'\n')
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .collect();
    if content.ends_with(b"\n") {
        lines.pop();
    }
    lines
}

/// Diff-style context trimming over a conflicted file's raw sections: a
/// resolved run keeps `DIFF_CONTEXT_LINES` on each region-facing flank
/// (the file's head and tail keep only the inner one) and an `Elided`
/// section stands in for the skipped middle.
fn trim_resolved_sections(
    sections: Vec<ConflictSection>,
    budget: &mut DiffBudget,
) -> Vec<ConflictSection> {
    let last = sections.len().saturating_sub(1);
    let mut out = Vec::with_capacity(sections.len());
    for (index, section) in sections.into_iter().enumerate() {
        match section {
            ConflictSection::Resolved { mut lines } => {
                let head = if index == 0 { 0 } else { DIFF_CONTEXT_LINES };
                let tail = if index == last { 0 } else { DIFF_CONTEXT_LINES };
                if lines.len() <= head + tail {
                    out.push(ConflictSection::Resolved { lines });
                    continue;
                }
                let elided = (lines.len() - head - tail) as u32;
                let tail_lines = lines.split_off(lines.len() - tail);
                let mut text = String::new();
                for line in lines.drain(head..) {
                    text.push_str(&line.segments[0].text);
                    text.push('\n');
                }
                if !lines.is_empty() {
                    out.push(ConflictSection::Resolved { lines });
                }
                out.push(ConflictSection::Elided {
                    lines: elided,
                    text: budget.keep(text),
                });
                if !tail_lines.is_empty() {
                    out.push(ConflictSection::Resolved { lines: tail_lines });
                }
            }
            other => out.push(other),
        }
    }
    out
}

/// True when every term of a conflicted tree value is a normal file (or
/// absent) — the conflicts the diff surface can render and the resolve
/// verbs can act on. Symlink and tree conflicts stay inbox-only.
fn file_only_conflict(value: &MergedTreeValue) -> bool {
    value
        .iter()
        .all(|term| matches!(term, None | Some(TreeValue::File { .. })))
}

/// Content for an appended conflicted file the structural renderer cannot
/// speak for. Both trees hold the identical entry (that is why the diff
/// stream skipped it), so there is no old/new story to tell: an oversized
/// side reports itself, a binary side compares as nothing but bytes, and
/// contents that merge cleanly (an executable-bit-only conflict) are a
/// contentless change.
fn unrenderable_conflict_content(file: &MaterializedFileConflictValue) -> FileDiffContent {
    if file.contents.iter().any(|side| side.len() > MAX_DIFF_FILE_BYTES) {
        return FileDiffContent::TooLarge;
    }
    if file.contents.iter().any(|side| side.contains(&0u8)) {
        return FileDiffContent::Binary {
            old_size: None,
            new_size: None,
        };
    }
    FileDiffContent::Text {
        gaps: vec![],
        hunks: Vec::new(),
        truncated: false,
    }
}

/// Merges path-ordered appended entries into a path-ordered list.
/// `item_paths` are the existing items' repo paths, index-aligned.
fn merge_by_path<T>(
    items: Vec<T>,
    item_paths: &[RepoPathBuf],
    extra: Vec<(RepoPathBuf, T)>,
) -> Vec<T> {
    if extra.is_empty() {
        return items;
    }
    let mut merged = Vec::with_capacity(items.len() + extra.len());
    let mut extra_iter = extra.into_iter().peekable();
    for (path, item) in item_paths.iter().zip(items) {
        while extra_iter.peek().is_some_and(|(p, _)| p < path) {
            merged.push(extra_iter.next().unwrap().1);
        }
        merged.push(item);
    }
    merged.extend(extra_iter.map(|(_, item)| item));
    merged
}

/// How a `SplitSelection` partitions one change's diff, plus the tree the
/// selected side builds. Shared by `split_change` (the selection becomes
/// the carved-off half) and `squash_into` (the selection moves into
/// another change).
struct SelectedChanges {
    /// The parent tree with the selected content applied: whole selected
    /// files restored from the change's tree, then the chosen hunks of
    /// partially selected files spliced in.
    tree: MergedTree,
    parent_tree: MergedTree,
    /// Files selected whole.
    whole_files: usize,
    /// Files with a subset of their hunks selected.
    partial_files: usize,
}

/// Builds the selected side of a file/hunk selection over one change's
/// diff. Whole files are the `restore_tree` fast path; a hunk entry
/// rebuilds its file as the parent side's content with just the chosen
/// hunks applied, where the hunks are re-derived from the trees here and
/// matched against the coordinates the panel rendered — a mismatch means
/// the change moved since then, and rewriting it anyway could carve
/// content the user never saw. Selections that change nothing are refused.
fn select_changes(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    change_id: &str,
    selection: &[SplitSelection],
) -> Result<SelectedChanges, BackendError> {
    // Partition the selection: whole files stay the restore_tree fast
    // path; hunk entries rebuild their file's content below.
    let mut paths = Vec::with_capacity(selection.len());
    let mut partial = HashMap::new();
    for entry in selection {
        let repo_path = RepoPathBuf::from_internal_string(entry.path.as_str()).map_err(|err| {
            BackendError::MutationFailed(format!("not a valid repository path: {err}"))
        })?;
        match entry.hunks.as_deref() {
            None => {}
            Some([]) => {
                return Err(BackendError::MutationFailed(format!(
                    "no hunks selected in {}",
                    entry.path
                )));
            }
            Some(hunks) => {
                partial.entry(repo_path.clone()).or_insert(hunks);
            }
        }
        paths.push(repo_path);
    }
    let commit_tree = commit.tree();
    let parent_tree = pollster::block_on(commit.parent_tree(repo.index())).map_err(snapshot_err)?;
    let copies = change_copy_records(repo, commit, Some(&paths))?;
    let matcher = FilesMatcher::new(paths);
    let mut stream = parent_tree.diff_with_copies(&commit_tree, &matcher, &copies);
    let mut whole_paths = Vec::new();
    let mut whole_files = 0;
    let mut partial_overrides: Vec<(RepoPathBuf, TreeValue)> = Vec::new();
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            // Selecting a rename moves the path along with the picked
            // contents. A copy leaves its independently editable source alone.
            if let Some((source, CopyOperation::Rename)) = &entry.path.source {
                whole_paths.push(source.clone());
            }
            let target = entry.path.target.clone();
            let Some(wanted) = partial.remove(&target) else {
                entry.values.map_err(snapshot_err)?;
                whole_paths.push(target);
                whole_files += 1;
                continue;
            };
            let (splice, executable, copy_id) =
                splice_file(&parent_tree, &commit_tree, entry, wanted, true).await?;
            let id = repo
                .store()
                .write_file(&target, &mut splice.content.as_slice())
                .await
                .map_err(mutation_err)?;
            partial_overrides.push((
                target,
                TreeValue::File {
                    id,
                    executable,
                    copy_id,
                },
            ));
        }
        Ok::<_, BackendError>(())
    })?;
    if let Some(path) = partial.keys().next() {
        return Err(BackendError::MutationFailed(format!(
            "{} does not change anything in {change_id}",
            path.as_internal_file_string()
        )));
    }
    let partial_files = partial_overrides.len();
    if whole_files == 0 && partial_files == 0 {
        return Err(BackendError::MutationFailed(format!(
            "none of the selected files change anything in {change_id}"
        )));
    }

    // The selected side's tree: the parent tree with the whole selected
    // paths restored from the change's tree, then the hunk-selected
    // files' rebuilt content layered on top.
    let selected_paths = FilesMatcher::new(
        whole_paths
            .iter()
            .chain(partial_overrides.iter().map(|(target, _)| target)),
    );
    let selected_tree = pollster::block_on(restore_tree(
        &commit_tree,
        &parent_tree,
        format!("commit {}", commit.id().hex()),
        "parents".to_owned(),
        &FilesMatcher::new(whole_paths),
    ))
    .map_err(mutation_err)?;
    let selected_tree = if partial_overrides.is_empty() {
        selected_tree
    } else {
        let mut builder = MergedTreeBuilder::new(selected_tree);
        for (file_path, value) in partial_overrides {
            builder.set_or_remove(file_path, Some(value));
        }
        pollster::block_on(builder.write_tree()).map_err(mutation_err)?
    };
    check_unselected_paths(&parent_tree, &selected_tree, &selected_paths)?;
    Ok(SelectedChanges {
        tree: selected_tree,
        parent_tree,
        whole_files,
        partial_files,
    })
}

/// A file/directory collision can turn an unchecked sibling into part of a
/// tree conflict. Refuse before committing or checking out such a selection.
fn check_unselected_paths(
    before: &MergedTree,
    after: &MergedTree,
    selected: &FilesMatcher,
) -> Result<(), BackendError> {
    let others = DifferenceMatcher::new(EverythingMatcher, selected);
    let mut diff = before.diff(after, &others);
    if let Some(entry) = pollster::block_on(diff.next()) {
        entry.values.map_err(snapshot_err)?;
        return Err(BackendError::MutationFailed(format!(
            "applying this selection would also change {}",
            entry.path.as_internal_file_string()
        )));
    }
    Ok(())
}

/// One hunk-selected file rebuilt from its freshly derived diff: the
/// parent side's content with a verified subset of the hunks applied.
struct HunkSplice {
    content: Vec<u8>,
    /// The wanted set covered every change the diff has — every hunk
    /// selected whole, or with line picks naming all its changed lines.
    all: bool,
}

/// What one freshly derived hunk contributes to the splice. For a partial
/// hunk the mask is indexed by its rendered lines.
#[derive(Clone)]
enum HunkPick {
    Unselected,
    Whole,
    Lines(Vec<bool>),
}

/// Derives `before → after`'s unified hunks exactly as the diff surface
/// rendered them, matches `wanted` against their coordinates, and splices
/// a subset onto the parent side's content: the wanted hunks — or just
/// their picked lines — themselves (`keep_wanted`; a split carves them
/// out) or their complement (a hunk restore discards them). A coordinate
/// or line pick that no longer matches means the change moved underneath
/// the surface — refused, because rewriting anyway could touch content
/// the user never saw. Binary and oversized files are refused too: their
/// hunks were never rendered, so there are no coordinates to trust.
fn splice_hunks(
    before_content: &[u8],
    after_content: &[u8],
    wanted: &[SplitHunk],
    display: &str,
    keep_wanted: bool,
) -> Result<HunkSplice, BackendError> {
    if before_content.contains(&0) || after_content.contains(&0) {
        return Err(BackendError::MutationFailed(format!(
            "{display} is binary; hunks cannot be selected — \
             check the whole file instead"
        )));
    }
    if before_content.len() > MAX_DIFF_FILE_BYTES || after_content.len() > MAX_DIFF_FILE_BYTES {
        return Err(BackendError::MutationFailed(format!(
            "{display} is too large to split by hunk — \
             check the whole file instead"
        )));
    }
    let raw_hunks = line_hunks(before_content, after_content, LineCompareMode::Exact);
    let mut chosen = vec![HunkPick::Unselected; raw_hunks.len()];
    for want in wanted {
        let starts = (want.old_start as usize, want.new_start as usize);
        // Unified hunks are in file order, regardless of the order of the picks.
        let found = raw_hunks
            .binary_search_by_key(&starts, |hunk| {
                (
                    hunk.left_line_range.start + 1,
                    hunk.right_line_range.start + 1,
                )
            })
            .ok()
            .filter(|&index| {
                let hunk = &raw_hunks[index];
                hunk.left_line_range.len() == want.old_lines as usize
                    && hunk.right_line_range.len() == want.new_lines as usize
            });
        let Some(found) = found else {
            return Err(BackendError::MutationFailed(format!(
                "the diff of {display} no longer matches the selected \
                 hunks — the change moved; refresh and try again"
            )));
        };
        chosen[found] = match want.lines.as_deref() {
            None => HunkPick::Whole,
            Some([]) => {
                return Err(BackendError::MutationFailed(format!(
                    "no lines selected in a hunk of {display}"
                )));
            }
            Some(picks) => {
                let mut picked = vec![false; raw_hunks[found].lines.len()];
                for &pick in picks {
                    match raw_hunks[found].lines.get(pick as usize) {
                        None => {
                            return Err(BackendError::MutationFailed(format!(
                                "the diff of {display} no longer matches the selected \
                                 hunks — the change moved; refresh and try again"
                            )));
                        }
                        Some((DiffLineKind::Context, _)) => {
                            return Err(BackendError::MutationFailed(format!(
                                "a context line of {display} was selected — only \
                                 added or removed lines carry a change to pick"
                            )));
                        }
                        Some(_) => picked[pick as usize] = true,
                    }
                }
                HunkPick::Lines(picked)
            }
        };
    }
    let all = chosen
        .iter()
        .zip(&raw_hunks)
        .all(|(pick, hunk)| match pick {
            HunkPick::Unselected => false,
            HunkPick::Whole => true,
            HunkPick::Lines(picked) => {
                hunk.lines
                    .iter()
                    .enumerate()
                    .all(|(index, (line_type, _))| {
                        matches!(line_type, DiffLineKind::Context) || picked[index]
                    })
            }
        });
    // Splice the kept hunks into the parent content. Left lines split
    // \n-inclusive, matching the diff's own line ranges, so unchanged
    // stretches (including skipped hunks) copy through byte-exact.
    let left_lines: Vec<&[u8]> = before_content.split_inclusive(|b| *b == b'\n').collect();
    let mut content: Vec<u8> = Vec::with_capacity(after_content.len());
    let mut cursor = 0usize;
    for (hunk, pick) in raw_hunks.iter().zip(&chosen) {
        // Whether any of this hunk's changes make it into the output;
        // hunks contributing nothing copy through the cursor path.
        let enters = match pick {
            HunkPick::Unselected => !keep_wanted,
            HunkPick::Whole => keep_wanted,
            HunkPick::Lines(_) => true,
        };
        if !enters {
            continue;
        }
        for line in &left_lines[cursor..hunk.left_line_range.start] {
            content.extend_from_slice(line);
        }
        for (index, (line_type, bytes)) in hunk.lines.iter().enumerate() {
            // A picked line's change applies on the `keep_wanted` side and
            // stays behind on the other; unpicked lines the reverse. An
            // applied removal drops the old line, an applied addition
            // emits the new one; context always copies through.
            let applies = match pick {
                HunkPick::Unselected => !keep_wanted,
                HunkPick::Whole => keep_wanted,
                HunkPick::Lines(picked) => picked[index] == keep_wanted,
            };
            let emit = match line_type {
                DiffLineKind::Context => true,
                DiffLineKind::Removed => !applies,
                DiffLineKind::Added => applies,
            };
            if emit {
                content.extend_from_slice(bytes);
            }
        }
        cursor = hunk.left_line_range.end;
    }
    for line in &left_lines[cursor..] {
        content.extend_from_slice(line);
    }
    Ok(HunkSplice { content, all })
}

/// How selections read in outcome summaries: "2 files", "parts of 1 file",
/// "1 file and parts of 2 more".
pub(crate) fn files_phrase(whole: usize, partial: usize) -> String {
    match (whole, partial) {
        (w, 0) => format!("{w} file{}", if w == 1 { "" } else { "s" }),
        (0, p) => format!("parts of {p} file{}", if p == 1 { "" } else { "s" }),
        (w, p) => format!("{w} file{} and parts of {p} more", if w == 1 { "" } else { "s" }),
    }
}

/// Rebuild a file from the same source and target that supplied the visible
/// hunks. A split retains the parent's mode, a discard retains the change's.
async fn splice_file(
    parent_tree: &MergedTree,
    commit_tree: &MergedTree,
    entry: CopiesTreeDiffEntry,
    wanted: &[SplitHunk],
    keep_wanted: bool,
) -> Result<(HunkSplice, bool, CopyId), BackendError> {
    let values = entry.values.map_err(snapshot_err)?;
    let (before, old) = split_file_side(parent_tree, entry.path.source(), values.before).await?;
    let (after, new) = split_file_side(commit_tree, entry.path.target(), values.after).await?;
    let display = entry.path.target.as_internal_file_string();
    let splice = splice_hunks(&old, &new, wanted, display, keep_wanted)?;
    let mode = if keep_wanted {
        before.or(after)
    } else {
        after.or(before)
    };
    let (executable, copy_id) = mode.ok_or_else(|| {
        BackendError::MutationFailed(format!("{display} does not change anything in this change"))
    })?;
    Ok((splice, executable, copy_id))
}

async fn split_file_side(
    tree: &MergedTree,
    path: &RepoPath,
    value: MergedTreeValue,
) -> Result<(Option<(bool, CopyId)>, Vec<u8>), BackendError> {
    use futures::io::AsyncReadExt as _;
    match value.into_resolved() {
        Ok(None) => Ok((None, Vec::new())),
        Ok(Some(TreeValue::File {
            id,
            executable,
            copy_id,
        })) => {
            let reader = tree
                .store()
                .read_file(path, &id)
                .await
                .map_err(snapshot_err)?;
            let mut content = Vec::new();
            reader
                .take(MAX_DIFF_FILE_BYTES as u64 + 1)
                .read_to_end(&mut content)
                .await
                .map_err(snapshot_err)?;
            Ok((Some((executable, copy_id)), content))
        }
        _ => Err(BackendError::MutationFailed(format!(
            "{} is not a regular file here (or is conflicted); hunks cannot \
             be selected — check the whole file instead",
            path.as_internal_file_string()
        ))),
    }
}

/// Use the same configured `trunk()` as jj's immutability boundary. Picking
/// a conventional branch independently can send a develop-based stack to
/// main, despite correctly treating develop's ancestors as immutable.
fn resolve_trunk(workspace: &Workspace, repo: &dyn Repo) -> Result<Option<TrunkRef>, BackendError> {
    let expr = resolve_revset_text(workspace, repo, "trunk()")
        .map_err(|err| BackendError::ConfigInvalid(format!("revset-aliases.\"trunk()\": {err}")))?;
    let ids = collect_revset(expr, repo, 2)?;
    let [target] = ids.as_slice() else {
        // No unambiguous destination: never fall back to an unrelated main.
        return Ok(None);
    };
    let definition = workspace
        .settings()
        .get_string(["revset-aliases", "trunk()"])
        .unwrap_or_default();
    let direct = definition.trim().trim_matches(['\'', '"']);
    let (direct_name, direct_remote) = direct.split_once('@').unwrap_or((direct, ""));
    // Definitions commonly wrap their reference in present()/latest() or
    // remote_bookmarks(exact:"develop"). Preserve that name even when a
    // conventional branch happens to point at the very same commit.
    let mentioned: HashSet<&str> = definition
        .split(|c: char| !c.is_alphanumeric() && !matches!(c, '-' | '_' | '/' | '.'))
        .collect();
    let mut candidates = Vec::new();
    for (symbol, reference) in repo.view().all_remote_bookmarks() {
        if symbol.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO
            && reference.target.as_normal() == Some(target)
        {
            candidates.push(TrunkRef {
                name: symbol.name.as_str().to_owned(),
                remote: Some(symbol.remote.as_str().to_owned()),
                target: target.clone(),
            });
        }
    }
    for (name, reference) in repo.view().local_bookmarks() {
        if reference.as_normal() == Some(target) {
            candidates.push(TrunkRef {
                name: name.as_str().to_owned(),
                remote: None,
                target: target.clone(),
            });
        }
    }
    candidates.sort_by_key(|candidate| {
        (
            candidate.name != direct_name,
            !mentioned.contains(candidate.name.as_str()),
            !direct_remote.is_empty() && candidate.remote.as_deref() != Some(direct_remote),
            !TRUNK_CANDIDATES.contains(&candidate.name.as_str()),
            candidate.remote.as_deref().map(remote_rank).unwrap_or(3),
            candidate.name.clone(),
        )
    });
    Ok(candidates.into_iter().next())
}

/// The commit landings are judged against and stacks are rebuilt on: the
/// branch `branch` as `remote` has it after the last fetch. The caller
/// names the branch, the one its plan was made for and a person
/// confirmed. `trunk()` is not asked again here. A fetch can change what
/// it answers: Jiji's default takes the latest of `main`, `master` and
/// `trunk`, so another of those moving ahead on the remote would switch
/// the destination in the middle of a run (the reason this takes a name).
/// And it can name a commit the remote does not have: a commit made on
/// the local `main` and not pushed becomes `trunk()`, while what lands,
/// lands on the remote's branch.
///
/// Without that branch from that remote there is nothing to judge
/// against, and the answer is the reason, for the caller to stop on. The
/// one exception is a repository that has nothing from `remote` at all
/// (this crate's test fixtures): it has no remote branch to be behind
/// of, and the local bookmark of that name answers.
fn landing_trunk(repo: &dyn Repo, remote: &str, branch: &str) -> Result<CommitId, String> {
    let view = repo.view();
    let symbol = RemoteRefSymbol {
        name: RefName::new(branch),
        remote: RemoteName::new(remote),
    };
    if let Some(target) = view.get_remote_bookmark(symbol).target.as_normal() {
        return Ok(target.clone());
    }
    let knows_remote = view.remote_bookmarks(RemoteName::new(remote)).next().is_some();
    match view.get_local_bookmark(RefName::new(branch)).as_normal() {
        Some(target) if !knows_remote => Ok(target.clone()),
        _ => Err(format!(
            "there is no \u{201c}{branch}\u{201d} from {remote} here to land on \u{2014} fetch, \
             and plan again"
        )),
    }
}

/// What applying the change from `from` to `to` on top of `onto` ends
/// with: the tree a rebase of those changes onto it would have.
fn reapply(
    onto: &MergedTree,
    from: &MergedTree,
    to: &MergedTree,
) -> Result<MergedTree, BackendError> {
    pollster::block_on(MergedTree::merge(Merge::from_vec(vec![
        (onto.clone(), "trunk".to_owned()),
        (from.clone(), "below the changes".to_owned()),
        (to.clone(), "the changes".to_owned()),
    ])))
    .map_err(snapshot_err)
}

/// The paths at which two trees differ, capped, and how many more there
/// are. Nothing when they are the same tree.
fn differing_paths(a: &MergedTree, b: &MergedTree) -> (Vec<String>, u32) {
    let mut paths: Vec<String> = Vec::new();
    let mut more = 0u32;
    if a.tree_ids() != b.tree_ids() {
        let mut stream = a.diff(b, &EverythingMatcher);
        pollster::block_on(async {
            while let Some(entry) = stream.next().await {
                if paths.len() < MAX_PREVIEW_PATHS {
                    paths.push(entry.path.as_internal_file_string().to_owned());
                } else {
                    more += 1;
                }
            }
        });
    }
    (paths, more)
}

/// How many commits of a stack `lands_as_tip` walks before it gives up.
const MAX_TIP_CHECK_COMMITS: usize = 500;

/// Where the branch that `entry` brought into trunk's line left that
/// line: the merge bases of `entry`'s first parent and `top`, the
/// branch's tip. One, usually; several when trunk and the branch merged
/// each other before. None when `entry` is `top` itself (trunk was moved
/// onto the branch and nothing was merged), or when `entry`'s first
/// parent has `top` in its history already. Then `entry` is not where the
/// branch came in (`entry_into` ran out of commits to walk), the merge
/// base would be `top` itself, and a span measured from there is empty
/// and holds whatever is asked of it.
fn branch_points(
    repo: &dyn Repo,
    entry: &Commit,
    top: &CommitId,
) -> Result<Vec<Commit>, BackendError> {
    if entry.id() == top {
        return Ok(Vec::new());
    }
    let Some(first) = entry.parent_ids().first() else {
        return Ok(Vec::new());
    };
    if is_ancestor(repo, top, first) {
        return Ok(Vec::new());
    }
    let bases = pollster::block_on(
        repo.index()
            .common_ancestors(std::slice::from_ref(first), std::slice::from_ref(top)),
    )
    .map_err(snapshot_err)?;
    bases
        .iter()
        .map(|base| repo.store().get_commit(base).map_err(snapshot_err))
        .collect()
}

/// How far back along trunk's first parents `entry_into` looks.
const MAX_ENTRY_WALK: usize = 10_000;

/// The commit on trunk's first-parent line where `commit`, an ancestor of
/// `tip`, entered it: the oldest one on that line that still has it as an
/// ancestor. For a merge commit that is the merge; for a branch trunk was
/// moved onto it is `commit` itself. A walk that runs out answers the
/// oldest commit it reached, which still has `commit` in its history.
fn entry_into(repo: &dyn Repo, commit: &CommitId, tip: &Commit) -> Result<Commit, BackendError> {
    let mut at = tip.clone();
    for _ in 0..MAX_ENTRY_WALK {
        let Some(first) = at.parent_ids().first() else {
            break;
        };
        if !is_ancestor(repo, commit, first) {
            break;
        }
        at = repo.store().get_commit(first).map_err(snapshot_err)?;
    }
    Ok(at)
}

/// Where a remote comes among several: `origin`, then `upstream`, then
/// the rest. The fabricated snapshot orders by it too.
pub(crate) fn remote_rank(name: &str) -> usize {
    match name {
        "origin" => 0,
        "upstream" => 1,
        _ => 2,
    }
}

fn all_revisions<C: FromIterator<CommitId>>(
    expr: Arc<ResolvedRevsetExpression>,
    repo: &dyn Repo,
) -> Result<C, BackendError> {
    let revset = expr.evaluate(repo).map_err(snapshot_err)?;
    revset
        .iter_blocking()
        .collect::<Result<_, _>>()
        .map_err(snapshot_err)
}

fn collect_revset(
    expr: Arc<ResolvedRevsetExpression>,
    repo: &dyn Repo,
    limit: usize,
) -> Result<Vec<CommitId>, BackendError> {
    let revset = expr.evaluate(repo).map_err(snapshot_err)?;
    revset
        .iter_blocking()
        .take(limit)
        .collect::<Result<_, _>>()
        .map_err(snapshot_err)
}

/// Look one commit past the last displayed row to distinguish a full
/// page from a partial history.
fn capped_revisions(
    expr: Arc<ResolvedRevsetExpression>,
    repo: &dyn Repo,
    limit: usize,
) -> Result<(Vec<CommitId>, bool), BackendError> {
    let mut ids = collect_revset(expr, repo, limit + 1)?;
    let truncated = ids.len() > limit;
    ids.truncate(limit);
    Ok((ids, truncated))
}

fn wc_node_kind(commit_id: &CommitId, wc_commit_id: &Option<CommitId>) -> NodeKind {
    if Some(commit_id) == wc_commit_id.as_ref() {
        NodeKind::WorkingCopy
    } else {
        NodeKind::Mutable
    }
}

/// The closest visible ancestor(s) for bases whose direct parents fall
/// outside the snapshot: these become jj's `~` elided-history links, so the
/// trunk line renders as one connected spine instead of disconnected
/// islands.
fn elided_base_links(
    repo: &dyn Repo,
    base_commits: &[Commit],
    change_ids: &HashMap<CommitId, String>,
) -> HashMap<CommitId, Vec<String>> {
    let mut links = HashMap::new();
    if base_commits.len() > MAX_LINKED_BASES {
        tracing::warn!(
            bases = base_commits.len(),
            limit = MAX_LINKED_BASES,
            "too many bases; skipping elided-history links"
        );
        return links;
    }
    for base in base_commits {
        if base
            .parent_ids()
            .iter()
            .any(|id| change_ids.contains_key(id))
        {
            continue; // a drawn parent already connects this base
        }
        let ancestors: Vec<&Commit> = base_commits
            .iter()
            .filter(|c| c.id() != base.id() && is_ancestor(repo, c.id(), base.id()))
            .collect();
        // Keep only the maximal ancestors: drop any that another candidate
        // sits above on the way to this base.
        let closest: Vec<String> = ancestors
            .iter()
            .filter(|c| {
                !ancestors
                    .iter()
                    .any(|d| d.id() != c.id() && is_ancestor(repo, c.id(), d.id()))
            })
            .filter_map(|c| change_ids.get(c.id()).cloned())
            .collect();
        if !closest.is_empty() {
            links.insert(base.id().clone(), closest);
        }
    }
    links
}

#[allow(clippy::too_many_arguments)]
fn graph_node(
    repo: &dyn Repo,
    view: &View,
    commit: &Commit,
    kind: NodeKind,
    held: bool,
    old_copies_held: bool,
    trunk: &Option<TrunkRef>,
    change_ids: &HashMap<CommitId, String>,
    divergent: &HashSet<CommitId>,
    elided_links: &HashMap<CommitId, Vec<String>>,
    commit_tags: &HashMap<CommitId, Vec<String>>,
    commit_remote_bookmarks: &HashMap<CommitId, Vec<String>>,
) -> GraphNode {
    let mut bookmarks: Vec<String> = view
        .local_bookmarks_for_commit(commit.id())
        .map(|(name, _)| name.as_str().to_owned())
        .collect();
    if let Some(trunk) = trunk {
        if &trunk.target == commit.id() && !bookmarks.iter().any(|b| b == &trunk.name) {
            bookmarks.insert(0, trunk.name.clone());
        }
    }

    // Parents are limited to commits the snapshot draws; emptiness only
    // matters for the part of the graph that is still worked on, so bases
    // skip the extra tree loads.
    let is_base = kind == NodeKind::Immutable && !held;
    let parents = commit
        .parent_ids()
        .iter()
        .filter_map(|id| change_ids.get(id).cloned())
        .collect();
    let is_empty = !is_base && commit_is_empty(repo, commit);
    let author_name = author_display(commit);

    GraphNode {
        id: change_ids
            .get(commit.id())
            .cloned()
            .unwrap_or_else(|| node_id(repo, commit)),
        change_id: short_change_id(repo, commit),
        commit_id: short_commit_id(repo, commit.id()),
        description: commit.description().trim().to_owned(),
        author: author_name,
        timestamp: format_timestamp(&commit.committer().timestamp),
        kind,
        parents,
        elided_parents: elided_links.get(commit.id()).cloned().unwrap_or_default(),
        bookmarks,
        tags: commit_tags.get(commit.id()).cloned().unwrap_or_default(),
        is_empty,
        has_conflict: commit.has_conflict(),
        is_divergent: divergent.contains(commit.id()),
        held,
        old_copies_held,
        remote_bookmarks: commit_remote_bookmarks
            .get(commit.id())
            .cloned()
            .unwrap_or_default(),
        parent_count: commit.parent_ids().len() as u32,
    }
}

/// `Commit::is_empty`, memoized for the process by commit id. Emptiness is
/// fixed by what the id already covers (tree and parents), but answering
/// it for a merge commit means merging the parents' trees: hundreds of
/// merges in mutable history made that most of every snapshot on a big
/// repo, and each refresh repeated it. Errors are not cached; they read as
/// not empty, as before.
fn commit_is_empty(repo: &dyn Repo, commit: &Commit) -> bool {
    /// Past this the memo starts over rather than grow without bound.
    const MAX_ENTRIES: usize = 100_000;
    static EMPTY: std::sync::OnceLock<std::sync::Mutex<HashMap<CommitId, bool>>> =
        std::sync::OnceLock::new();
    let memo = EMPTY.get_or_init(Default::default);
    let lock = || memo.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(&empty) = lock().get(commit.id()) {
        return empty;
    }
    let Ok(empty) = pollster::block_on(commit.is_empty(repo.index())) else {
        return false;
    };
    let mut memo = lock();
    if memo.len() >= MAX_ENTRIES {
        memo.clear();
    }
    memo.insert(commit.id().clone(), empty);
    empty
}

/// The author name the UI shows: the name, or the email's local part when
/// the name is empty.
fn author_display(commit: &Commit) -> String {
    let author = commit.author();
    if !author.name.is_empty() {
        author.name.clone()
    } else {
        author.email.split('@').next().unwrap_or_default().to_owned()
    }
}

#[allow(clippy::too_many_arguments)]
fn build_workstreams(
    repo: &dyn Repo,
    view: &View,
    mutable_commits: &[Commit],
    mutable_set: &HashSet<CommitId>,
    wc_commit_id: &Option<CommitId>,
    trunk: &Option<TrunkRef>,
    change_ids: &HashMap<CommitId, String>,
) -> Vec<WorkstreamSummary> {
    let by_id: HashMap<&CommitId, &Commit> =
        mutable_commits.iter().map(|c| (c.id(), c)).collect();
    let mut has_mutable_child: HashSet<&CommitId> = HashSet::new();
    for commit in mutable_commits {
        for parent in commit.parent_ids() {
            if mutable_set.contains(parent) {
                has_mutable_child.insert(parent);
            }
        }
    }

    // `mutable_commits` is child-before-parent, so heads come out newest-ish
    // first, matching how the sidebar should rank sibling stacks.
    let heads = mutable_commits
        .iter()
        .filter(|c| !has_mutable_child.contains(c.id()));

    let mut claimed: HashSet<CommitId> = HashSet::new();
    let mut workstreams = Vec::new();
    // Keep each existing head's chain first. A merge can leave its other
    // parent unclaimed even though that parent has a mutable child.
    for head in heads.chain(mutable_commits) {
        if claimed.contains(head.id()) {
            continue;
        }
        let mut chain: Vec<&Commit> = Vec::new();
        let mut cursor = head;
        loop {
            chain.push(cursor);
            claimed.insert(cursor.id().clone());
            let next = cursor
                .parent_ids()
                .iter()
                .find(|id| mutable_set.contains(*id) && !claimed.contains(*id))
                .and_then(|id| by_id.get(id));
            match next {
                Some(commit) => cursor = commit,
                None => break,
            }
        }

        let bookmark = chain.iter().find_map(|commit| {
            view.local_bookmarks_for_commit(commit.id())
                .map(|(name, _)| name.as_str().to_owned())
                .next()
        });
        let title = bookmark
            .as_deref()
            .map(title_from_bookmark)
            .or_else(|| {
                chain.iter().find_map(|commit| {
                    let line = commit.description().lines().next().unwrap_or("").trim();
                    (!line.is_empty()).then(|| line.to_owned())
                })
            })
            .unwrap_or_else(|| "Anonymous work".to_owned());

        let is_active = wc_commit_id
            .as_ref()
            .is_some_and(|wc| chain.iter().any(|c| c.id() == wc));
        let head_short = change_ids
            .get(head.id())
            .cloned()
            .unwrap_or_else(|| short_change_id(repo, head));

        workstreams.push(WorkstreamSummary {
            id: format!("ws-{head_short}"),
            title,
            node_ids: chain
                .iter()
                .filter_map(|c| change_ids.get(c.id()).cloned())
                .collect(),
            bookmark,
            is_active,
            behind_trunk: trunk
                .as_ref()
                .map(|t| count_behind(repo, head.id(), &t.target))
                .unwrap_or(0),
        });
    }

    workstreams.sort_by_key(|ws| !ws.is_active);
    workstreams
}

fn count_behind(repo: &dyn Repo, head: &CommitId, trunk: &CommitId) -> u32 {
    let expr: Arc<ResolvedRevsetExpression> = RevsetExpression::commits(vec![head.clone()])
        .range(&RevsetExpression::commits(vec![trunk.clone()]));
    match expr.evaluate(repo) {
        Ok(revset) => revset
            .iter_blocking()
            .take(MAX_BEHIND_COUNT)
            .filter(|id| id.is_ok())
            .count() as u32,
        Err(_) => 0,
    }
}

fn title_from_bookmark(name: &str) -> String {
    let spaced = name.replace(['-', '_'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => spaced,
    }
}

fn build_bookmarks(
    repo: &dyn Repo,
    trunk: &Option<TrunkRef>,
    conflicts: &mut Vec<ConflictItem>,
    change_ids: &mut HashMap<CommitId, String>,
) -> Result<Vec<BookmarkState>, BackendError> {
    let view = repo.view();
    let trunk_name = trunk.as_ref().map(|t| t.name.as_str());
    let mut bookmarks = Vec::new();

    // Which targets trunk already contains, for every bookmark in one walk
    // over trunk's ancestry: an ancestry check per bookmark walks history
    // from trunk each time, which a repo with thousands of remote branches
    // cannot afford on every refresh.
    let merged: HashSet<CommitId> = match trunk {
        Some(trunk) => {
            let targets: Vec<CommitId> = view
                .bookmarks()
                .flat_map(|(_, targets)| {
                    let remote_ids = targets
                        .remote_refs
                        .into_iter()
                        .filter(|(remote, _)| *remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO)
                        .flat_map(|(_, remote_ref)| remote_ref.target.present_adds());
                    targets.local_target.present_adds().chain(remote_ids)
                })
                .cloned()
                .collect();
            let expr: Arc<ResolvedRevsetExpression> = RevsetExpression::commits(targets)
                .intersection(&RevsetExpression::commit(trunk.target.clone()).ancestors());
            let revset = expr.evaluate(repo).map_err(snapshot_err)?;
            revset
                .iter_blocking()
                .collect::<Result<_, _>>()
                .map_err(snapshot_err)?
        }
        None => HashSet::new(),
    };

    // Target-commit facts every entry carries: merged-into-trunk (deleting
    // is cleanup, not loss) and display metadata for surfaces that render
    // bookmarks without the commit drawn (the bookmarks manager). Trunk's
    // own bookmark never reads as merged — callers mask it by `is_trunk`.
    let target_facts =
        |id: &CommitId| -> Result<(bool, String, String, String), BackendError> {
            let is_merged = merged.contains(id);
            let commit = repo.store().get_commit(id).map_err(snapshot_err)?;
            Ok((
                is_merged,
                commit
                    .description()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                author_display(&commit),
                format_timestamp(&commit.committer().timestamp),
            ))
        };

    for (name, targets) in view.bookmarks() {
        let local_target = targets.local_target;

        // Remote refs the local entry does not summarize: every remote ref
        // when no local bookmark exists (a teammate's work, or leftovers to
        // clean up), and *untracked* refs even beside a local one — jj
        // treats those as independent refs, and they may point anywhere.
        // One entry per remote; jj's hidden colocated `git` remote is
        // excluded like everywhere else.
        for (remote, remote_ref) in &targets.remote_refs {
            if *remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
                continue;
            }
            let tracked = remote_ref.state == RemoteRefState::Tracked;
            if local_target.is_present() && tracked {
                continue;
            }
            let Some(remote_id) = remote_ref.target.present_adds().next() else {
                continue;
            };
            let (is_merged, target_description, target_author, target_timestamp) =
                target_facts(remote_id)?;
            // A same-name local entry claims trunk; only a truly
            // remote-only ref can be the trunk entry.
            let is_trunk = local_target.is_absent()
                && Some(name.as_str()) == trunk_name
                && trunk
                    .as_ref()
                    .is_some_and(|t| t.remote.as_deref() == Some(remote.as_str()));
            bookmarks.push(BookmarkState {
                name: name.as_str().to_owned(),
                target: node_id_for(repo, remote_id, change_ids)?,
                remote: Some(remote.as_str().to_owned()),
                sync: SyncState::RemoteOnly,
                is_trunk,
                is_local: false,
                tracked,
                is_merged: is_merged && !is_trunk,
                target_description,
                target_author,
                target_timestamp,
                remote_has_unmerged: false,
            });
        }
        if local_target.is_absent() {
            continue;
        }
        if !local_target.is_resolved() {
            let targets = local_target
                .present_adds()
                .map(|id| node_id_for(repo, id, change_ids))
                .collect::<Result<Vec<_>, _>>()?;
            conflicts.push(ConflictItem::bookmark(name.as_str(), targets));
        }
        let Some(local_id) = local_target.present_adds().next() else {
            continue;
        };

        let tracked_remote = targets
            .remote_refs
            .iter()
            .filter(|(remote, remote_ref)| {
                *remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO
                    && remote_ref.state == RemoteRefState::Tracked
                    && remote_ref.target.is_present()
            })
            .min_by_key(|(remote, _)| (remote_rank(remote.as_str()), remote.as_str().to_owned()));

        let (remote, sync, remote_has_unmerged) = match tracked_remote {
            None => (None, SyncState::LocalOnly, false),
            Some((remote, remote_ref)) => {
                let sync = classify_sync(repo, local_id, remote_ref.target.present_adds().next());
                // Only a bookmark behind or beside its remote can lack a
                // commit of the remote's; the others skip the walk.
                let unmerged = matches!(sync, SyncState::Behind | SyncState::Diverged)
                    && remote_has_unmerged(repo, local_target, &remote_ref.target)?;
                (Some(remote.as_str().to_owned()), sync, unmerged)
            }
        };

        let (is_merged, target_description, target_author, target_timestamp) =
            target_facts(local_id)?;
        let is_trunk = Some(name.as_str()) == trunk_name;
        bookmarks.push(BookmarkState {
            name: name.as_str().to_owned(),
            target: node_id_for(repo, local_id, change_ids)?,
            tracked: remote.is_some(),
            remote,
            sync,
            is_trunk,
            is_local: true,
            is_merged: is_merged && !is_trunk,
            target_description,
            target_author,
            target_timestamp,
            remote_has_unmerged,
        });
    }

    // A trunk no bookmark entry claimed (e.g. its remote ref sits behind a
    // conflicted local target) still needs an entry: the UI finds the trunk
    // node through it.
    if let Some(trunk) = trunk {
        if !bookmarks.iter().any(|b| b.is_trunk) {
            let (_, target_description, target_author, target_timestamp) =
                target_facts(&trunk.target)?;
            bookmarks.push(BookmarkState {
                name: trunk.name.clone(),
                target: node_id_for(repo, &trunk.target, change_ids)?,
                remote: trunk.remote.clone(),
                sync: SyncState::Synced,
                is_trunk: true,
                is_local: false,
                tracked: true,
                is_merged: false,
                target_description,
                target_author,
                target_timestamp,
                remote_has_unmerged: false,
            });
        }
    }

    Ok(bookmarks)
}

/// Whether the remote's branch holds a commit the local bookmark lacks
/// (`BookmarkState::remote_has_unmerged`): one in the remote target's
/// history, outside the local target's, that is still visible. A commit
/// rewritten or abandoned here is hidden, and the remote keeping its old
/// version is what every push of rewritten work replaces; a commit someone
/// else pushed and a fetch brought is visible until it is in the
/// bookmark's history or thrown away.
fn remote_has_unmerged(
    repo: &dyn Repo,
    local: &RefTarget,
    remote: &RefTarget,
) -> Result<bool, BackendError> {
    let local_ids: Vec<CommitId> = local.present_adds().cloned().collect();
    let remote_ids: Vec<CommitId> = remote.present_adds().cloned().collect();
    let only_on_remote: Arc<ResolvedRevsetExpression> = RevsetExpression::commits(local_ids)
        .range(&RevsetExpression::commits(remote_ids))
        .intersection(&RevsetExpression::visible_heads().ancestors());
    let revset = only_on_remote.evaluate(repo).map_err(snapshot_err)?;
    Ok(!revset.is_empty().block_on().map_err(snapshot_err)?)
}

fn classify_sync(repo: &dyn Repo, local_id: &CommitId, remote_id: Option<&CommitId>) -> SyncState {
    let Some(remote_id) = remote_id else {
        return SyncState::Ahead;
    };
    if remote_id == local_id {
        SyncState::Synced
    } else if is_ancestor(repo, remote_id, local_id) {
        SyncState::Ahead
    } else if is_ancestor(repo, local_id, remote_id) {
        SyncState::Behind
    } else {
        SyncState::Diverged
    }
}

fn is_ancestor(repo: &dyn Repo, ancestor: &CommitId, descendant: &CommitId) -> bool {
    pollster::block_on(repo.index().is_ancestor(ancestor, descendant)).unwrap_or(false)
}

/// jj renders change ids in reverse hex ("z-k" digits). Eight characters is
/// jj's display default; extend only if needed for uniqueness.
fn short_change_id(repo: &dyn Repo, commit: &Commit) -> String {
    let change_id = commit.change_id();
    let len = pollster::block_on(repo.shortest_unique_change_id_prefix_len(change_id))
        .unwrap_or(8)
        .max(8);
    let full = hex_util::encode_reverse_hex(change_id.as_bytes());
    full[..len.min(full.len())].to_owned()
}

/// jj's `??` state: several visible commits share this commit's change id.
/// Index errors report as not-divergent — anything genuinely broken fails
/// the surrounding revset evaluation first.
fn is_divergent(repo: &dyn Repo, commit: &Commit) -> bool {
    pollster::block_on(repo.resolve_change_id(commit.change_id()))
        .ok()
        .flatten()
        .is_some_and(|targets| targets.is_divergent())
}

/// The id a snapshot addresses this commit by (`GraphNode::id`): its short
/// change id when that names exactly this commit, otherwise its short
/// commit id — like the CLI, which falls back to commit ids for the copies
/// of a divergent change and for hidden commits. A hidden commit shares its
/// change id with the change's visible commit (a remote bookmark still on
/// the pre-rewrite commit), and both can be drawn: keyed by change id they
/// would collide in the snapshot, and the id would resolve to the visible
/// commit instead.
fn node_id(repo: &dyn Repo, commit: &Commit) -> String {
    if change_id_names_commit(repo, commit) {
        short_change_id(repo, commit)
    } else {
        short_commit_id(repo, commit.id())
    }
}

/// Whether the change id resolves to this commit alone: it is the change's
/// only visible commit. Index errors answer no, so the commit goes by its
/// commit id, which always resolves.
fn change_id_names_commit(repo: &dyn Repo, commit: &Commit) -> bool {
    pollster::block_on(repo.resolve_change_id(commit.change_id()))
        .ok()
        .flatten()
        .is_some_and(|targets| !targets.is_divergent() && targets.has_visible(commit.id()))
}

/// The id a mutation's selection follows (`MutationOutcome::target_change`):
/// the short change id — which resolves to the change's current commit
/// even when `commit` is a version the mutation has since rewritten again —
/// or the short commit id for a copy of a divergent change.
fn display_id(repo: &dyn Repo, commit: &Commit) -> String {
    if is_divergent(repo, commit) {
        short_commit_id(repo, commit.id())
    } else {
        short_change_id(repo, commit)
    }
}

fn node_id_for(
    repo: &dyn Repo,
    commit_id: &CommitId,
    change_ids: &mut HashMap<CommitId, String>,
) -> Result<String, BackendError> {
    if let Some(existing) = change_ids.get(commit_id) {
        return Ok(existing.clone());
    }
    let commit = repo.store().get_commit(commit_id).map_err(snapshot_err)?;
    let short = node_id(repo, &commit);
    change_ids.insert(commit_id.clone(), short.clone());
    Ok(short)
}

/// Display id for a commit id outside the snapshot's cache (bookmark
/// targets or the working copy resolved during a mutation).
fn display_id_of(repo: &dyn Repo, commit_id: &CommitId) -> Result<String, BackendError> {
    let commit = repo.store().get_commit(commit_id).map_err(snapshot_err)?;
    Ok(display_id(repo, &commit))
}

fn short_commit_id(repo: &dyn Repo, commit_id: &CommitId) -> String {
    let len = pollster::block_on(repo.index().shortest_unique_commit_id_prefix_len(commit_id))
        .unwrap_or(8)
        .max(8);
    let full = commit_id.hex();
    full[..len.min(full.len())].to_owned()
}

fn format_timestamp(timestamp: &Timestamp) -> String {
    timestamp
        .to_zoned()
        .map(|zoned| zoned.strftime("%Y-%m-%dT%H:%M:%S%.f%:z").to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests;
