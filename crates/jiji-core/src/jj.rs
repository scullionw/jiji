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

/// "a", "a and b", "a, b and c". The fabricated backend words its
/// summaries with it too.
pub(crate) fn name_list(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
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
fn files_phrase(whole: usize, partial: usize) -> String {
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
mod tests {
    use jj_lib::backend::{CopyId, TreeValue};
    use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
    use jj_lib::merged_tree::MergedTree;
    use jj_lib::merged_tree_builder::MergedTreeBuilder;
    use jj_lib::op_store::RefTarget;
    use jj_lib::ref_name::WorkspaceName;
    use jj_lib::repo_path::RepoPathBuf;
    use jj_lib::settings::UserSettings;
    use jj_lib::store::Store;
    use jj_lib::transaction::Transaction;

    use super::*;

    /// A backend that ignores this machine's `~/.config/jj`, so tests only
    /// see jj-lib defaults, Jiji's default aliases, and per-repo config.
    fn test_backend() -> JjBackend {
        JjBackend::with_user_config(UserConfigSource::None)
    }

    /// Writes repo-scoped config the legacy way (`.jj/repo/config.toml`),
    /// which the loader resolves without consulting platform directories.
    fn write_repo_config(root: &Path, text: &str) {
        std::fs::write(root.join(".jj/repo/config.toml"), text).unwrap();
    }

    fn test_settings() -> UserSettings {
        let mut config = StackedConfig::with_defaults();
        config.add_layer(
            ConfigLayer::parse(
                ConfigSource::User,
                "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
                 operation.username = \"test-user\"\noperation.hostname = \"test-host\"\n",
            )
            .unwrap(),
        );
        UserSettings::from_config_and_home_dir(config, None).unwrap()
    }

    /// The workspace every test repository starts with.
    const DEFAULT: &WorkspaceName = WorkspaceName::DEFAULT;

    /// `Workspace::load`, which jj-lib 0.46 split into a loader factory and
    /// a loader.
    fn load_workspace(
        settings: &UserSettings,
        root: &Path,
        store_factories: &jj_lib::store_factories::StoreFactories,
        working_copy_factories: &jj_lib::workspace::WorkingCopyFactories,
    ) -> Result<Workspace, jj_lib::workspace::WorkspaceLoadError> {
        DefaultWorkspaceLoaderFactory
            .create(root)
            .and_then(|loader| loader.load(settings, store_factories, working_copy_factories))
    }

    fn write_commit(tx: &mut Transaction, parents: Vec<CommitId>, description: &str) -> Commit {
        let tree = tx.repo_mut().store().empty_merged_tree();
        write_commit_with_tree(tx, parents, description, tree)
    }

    fn write_commit_with_tree(
        tx: &mut Transaction,
        parents: Vec<CommitId>,
        description: &str,
        tree: MergedTree,
    ) -> Commit {
        let builder = tx.repo_mut().new_commit(parents, tree).set_description(description);
        pollster::block_on(builder.write()).unwrap()
    }

    /// A resolved tree containing exactly `files` (path, contents).
    fn file_tree<T: AsRef<[u8]>>(store: &Arc<Store>, files: &[(&str, T)]) -> MergedTree {
        let mut builder = MergedTreeBuilder::new(store.empty_merged_tree());
        for (path, contents) in files {
            let repo_path = RepoPathBuf::from_internal_string(*path).unwrap();
            let mut reader = contents.as_ref();
            let id = pollster::block_on(store.write_file(&repo_path, &mut reader)).unwrap();
            builder.set_or_remove(
                repo_path,
                Some(TreeValue::File {
                    id,
                    executable: false,
                    copy_id: CopyId::placeholder(),
                }),
            );
        }
        pollster::block_on(builder.write_tree()).unwrap()
    }

    /// root ── trunk(main) ── feature(feature-a) ── wc (undescribed, edited)
    ///     └── side (anonymous head, behind trunk by one)
    fn build_test_repo(root: &Path) {
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, root, DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let mut tx = repo.start_transaction();

        let trunk = write_commit(&mut tx, vec![root_commit_id.clone()], "release: cut 1.0");
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(trunk.id().clone()));

        let feature = write_commit(&mut tx, vec![trunk.id().clone()], "feat: first change");
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("feature-a"),
            RefTarget::normal(feature.id().clone()),
        );

        let wc = write_commit(&mut tx, vec![feature.id().clone()], "");
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();

        write_commit(&mut tx, vec![root_commit_id], "wip: side experiment");

        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up test stack")).unwrap();
    }

    #[test]
    fn open_rejects_non_jj_directories() {
        let dir = tempfile::tempdir().unwrap();
        let err = test_backend().open(dir.path()).unwrap_err();
        assert!(matches!(err, BackendError::NotAJjRepo(_)));
    }

    #[test]
    fn configured_trunk_drives_snapshot_and_publish_destination() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let (_, repo) = backend.load_repo_at_head(dir.path()).unwrap();
        let main = repo.view().get_local_bookmark(RefName::new("main")).clone();
        let mut tx = repo.start_transaction();
        // Even when both names point at the same commit, the configured
        // develop name is the destination, not the conventional main.
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("develop"), main);
        pollster::block_on(tx.commit("add develop")).unwrap();
        write_repo_config(dir.path(), "[revset-aliases]\n 'trunk()' = 'develop'\n");
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(snapshot.trunk_bookmark, "develop");
        assert!(snapshot
            .bookmarks
            .iter()
            .any(|b| b.name == "develop" && b.is_trunk));
        assert!(!snapshot
            .bookmarks
            .iter()
            .any(|b| b.name == "main" && b.is_trunk));
        write_repo_config(
            dir.path(),
            "[revset-aliases]\n 'trunk()' = 'latest(bookmarks(exact:\"develop\"))'\n",
        );
        assert_eq!(backend.open(dir.path()).unwrap().trunk_bookmark, "develop");

        // A different tip must also drive the immutability boundary.
        let (_, repo) = backend.load_repo_at_head(dir.path()).unwrap();
        let feature = repo
            .view()
            .get_local_bookmark(RefName::new("feature-a"))
            .clone();
        let mut tx = repo.start_transaction();
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("develop"), feature);
        pollster::block_on(tx.commit("advance develop")).unwrap();
        let snapshot = backend.open(dir.path()).unwrap();
        let develop = snapshot.bookmarks.iter().find(|b| b.is_trunk).unwrap();
        assert_eq!(develop.name, "develop");
        assert_eq!(
            snapshot
                .nodes
                .iter()
                .find(|n| n.id == develop.target)
                .unwrap()
                .kind,
            NodeKind::Immutable
        );
    }

    #[test]
    fn trunk_alias_errors_never_fall_back_to_main() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        write_repo_config(
            dir.path(),
            "[revset-aliases]\n 'trunk()' = 'unknown-branch'\n",
        );
        assert!(matches!(
            test_backend().open(dir.path()),
            Err(BackendError::ConfigInvalid(_))
        ));
    }

    #[test]
    fn open_builds_snapshot_from_real_repo() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());

        let snapshot = test_backend().open(dir.path()).unwrap();

        assert_eq!(snapshot.backend, "jj-lib");
        assert_eq!(snapshot.trunk_bookmark, "main");
        assert!(!snapshot.working_copy.is_empty());

        // The working copy renders as an empty, undescribed draft node.
        let wc_node = snapshot
            .nodes
            .iter()
            .find(|n| n.id == snapshot.working_copy)
            .expect("working copy node present");
        assert_eq!(wc_node.kind, NodeKind::WorkingCopy);
        assert_eq!(wc_node.description, "");
        assert!(wc_node.is_empty);
        assert!(!wc_node.has_conflict);
        assert_eq!(wc_node.author, "Test User");

        // Trunk appears as an immutable base carrying the main bookmark, and
        // the trunk bookmark points at it.
        let trunk_bookmark = snapshot
            .bookmarks
            .iter()
            .find(|b| b.is_trunk)
            .expect("trunk bookmark present");
        assert_eq!(trunk_bookmark.name, "main");
        assert_eq!(trunk_bookmark.sync, SyncState::LocalOnly);
        let trunk_node = snapshot
            .nodes
            .iter()
            .find(|n| n.id == trunk_bookmark.target)
            .expect("trunk node present");
        assert_eq!(trunk_node.kind, NodeKind::Immutable);
        assert!(trunk_node.bookmarks.contains(&"main".to_owned()));

        // The root commit is in the snapshot (the side stack sits on it), so
        // trunk links to it as a drawn parent and needs no elided link.
        let root_node = snapshot
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Immutable && n.id != trunk_node.id)
            .expect("root base present");
        assert_eq!(trunk_node.parents, vec![root_node.id.clone()]);
        assert!(trunk_node.elided_parents.is_empty());

        // The active workstream is the bookmark stack under the working copy.
        let active = snapshot
            .workstreams
            .iter()
            .find(|ws| ws.is_active)
            .expect("active workstream present");
        assert_eq!(active.node_ids.len(), 2);
        assert_eq!(active.node_ids[0], snapshot.working_copy);
        assert_eq!(active.bookmark.as_deref(), Some("feature-a"));
        assert_eq!(active.title, "Feature a");
        assert_eq!(active.behind_trunk, 0);
        assert_eq!(snapshot.workstreams[0].id, active.id);

        // Parent links stay within the snapshot's change-id namespace.
        let feature_id = &active.node_ids[1];
        assert_eq!(&wc_node.parents, std::slice::from_ref(feature_id));

        // The anonymous side commit forms its own workstream, one behind trunk.
        let side = snapshot
            .workstreams
            .iter()
            .find(|ws| !ws.is_active)
            .expect("sibling workstream present");
        assert_eq!(side.title, "wip: side experiment");
        assert_eq!(side.node_ids.len(), 1);
        assert!(side.bookmark.is_none());
        assert_eq!(side.behind_trunk, 1);

        // Local bookmarks without remotes are local-only.
        let feature_bookmark = snapshot
            .bookmarks
            .iter()
            .find(|b| b.name == "feature-a")
            .expect("feature bookmark present");
        assert_eq!(feature_bookmark.sync, SyncState::LocalOnly);
        assert!(feature_bookmark.remote.is_none());
        assert_eq!(&feature_bookmark.target, feature_id);

        // Operation log is newest-first with the head op marked current.
        assert!(snapshot.operations.len() >= 2);
        assert_eq!(snapshot.operations[0].description, "set up test stack");
        assert!(snapshot.operations[0].is_current);
        assert!(snapshot.operations.iter().skip(1).all(|op| !op.is_current));

        // The default workspace is reported with its working-copy node.
        assert_eq!(snapshot.workspaces.len(), 1);
        assert!(snapshot.workspaces[0].is_default);
        assert_eq!(
            snapshot.workspaces[0].working_copy_node.as_deref(),
            Some(snapshot.working_copy.as_str())
        );

        assert!(snapshot.conflicts.is_empty());
    }

    #[test]
    fn snapshot_surfaces_tags_on_their_commits() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let mut tx = repo.start_transaction();

        let tagged = write_commit(&mut tx, vec![root_commit_id], "release: cut 1.0");
        tx.repo_mut()
            .set_local_tag_target(RefName::new("v1.0"), RefTarget::normal(tagged.id().clone()));
        tx.repo_mut()
            .set_local_tag_target(RefName::new("v1.0-rc1"), RefTarget::normal(tagged.id().clone()));

        let wc = write_commit(&mut tx, vec![tagged.id().clone()], "");
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up tagged history")).unwrap();

        let snapshot = test_backend().open(dir.path()).unwrap();

        // Both tags land on the tagged commit, in name order.
        let tagged_node = node_by_description(&snapshot, "release: cut 1.0");
        assert_eq!(tagged_node.tags, vec!["v1.0".to_owned(), "v1.0-rc1".to_owned()]);

        // Untagged commits carry none.
        let wc_node = snapshot
            .nodes
            .iter()
            .find(|n| n.id == snapshot.working_copy)
            .expect("working copy node present");
        assert!(wc_node.tags.is_empty());
    }

    /// ```text
    /// root ── first ── wip (working copy) ──┐
    ///    │        └── other ────────────── joined
    ///    │        └─────────┐
    ///    └── side ──────── merged (main)
    /// ```
    /// The snapshot draws the parents of the work it draws and not the
    /// parents of the bases under it: trunk's merge is drawn with one of
    /// its two parents, and `parent_count` still says it is a merge.
    #[test]
    fn parent_count_counts_the_parents_the_snapshot_does_not_draw() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let mut tx = repo.start_transaction();
        let first = write_commit(&mut tx, vec![root_commit_id.clone()], "first");
        let side = write_commit(&mut tx, vec![root_commit_id], "side");
        let merged = write_commit(
            &mut tx,
            vec![first.id().clone(), side.id().clone()],
            "merge side",
        );
        let trunk = RefTarget::normal(merged.id().clone());
        tx.repo_mut().set_local_bookmark_target(RefName::new("main"), trunk);
        let wip = write_commit(&mut tx, vec![first.id().clone()], "wip");
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wip)).unwrap();
        let other = write_commit(&mut tx, vec![first.id().clone()], "other");
        write_commit(&mut tx, vec![wip.id().clone(), other.id().clone()], "joined");
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up merges")).unwrap();

        let snapshot = test_backend().open(dir.path()).unwrap();
        let first = node_by_description(&snapshot, "first");
        let wip = node_by_description(&snapshot, "wip");
        let other = node_by_description(&snapshot, "other");

        // Trunk's merge: the second parent is not in the snapshot at all.
        let merged = node_by_description(&snapshot, "merge side");
        assert!(!snapshot.nodes.iter().any(|n| n.description == "side"));
        assert_eq!(merged.parents, vec![first.id.clone()]);
        assert_eq!(merged.parent_count, 2);

        // A merge in the work that is drawn has both, and the counts agree.
        let joined = node_by_description(&snapshot, "joined");
        assert_eq!(joined.parents, vec![wip.id.clone(), other.id.clone()]);
        assert_eq!(joined.parent_count, 2);

        // An ordinary change has one parent, drawn (`wip` on `first`) or
        // not (`first` on the root).
        assert_eq!(wip.parents, vec![first.id.clone()]);
        assert_eq!(wip.parent_count, 1);
        assert!(first.parents.is_empty());
        assert_eq!(first.parent_count, 1);
    }

    /// jj abandons the working copy it leaves when that is empty and
    /// undescribed, a head, and nothing else refers to it. The snapshot
    /// says so by naming the parent such a working copy stands for, and
    /// says nothing as soon as one of those stops being true.
    #[test]
    fn a_disposable_working_copy_stands_for_its_parent() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let root = dir.path();
        let backend = test_backend();
        let stands_for = |view: &SnapshotView| {
            backend.open_with(root, view).unwrap().working_copy_stands_for
        };
        let default = SnapshotView::default();

        // root ── trunk(main) ── feature(feature-a) ── wc (empty, undescribed)
        let before = backend.open(root).unwrap();
        let wc = before.working_copy.clone();
        let feature = node_by_description(&before, "feat: first change").id.clone();
        let side = node_by_description(&before, "wip: side experiment").id.clone();
        assert_eq!(stands_for(&default), Some(feature.clone()));

        // A local bookmark on it: jj keeps a commit a bookmark names.
        backend.create_bookmark(root, "wip", &wc).unwrap();
        assert_eq!(stands_for(&default), None);
        backend.delete_bookmark(root, "wip").unwrap();
        assert_eq!(stands_for(&default), Some(feature.clone()));

        // A local tag on it.
        let tag = |target: RefTarget| {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let mut tx = repo.start_transaction();
            tx.repo_mut().set_local_tag_target(RefName::new("v0"), target);
            pollster::block_on(tx.commit("tag the working copy")).unwrap();
        };
        let wc_commit = {
            let (_workspace, repo) = backend.load_repo_at_head(root).unwrap();
            resolve_change_commit(&repo, &wc).unwrap()
        };
        tag(RefTarget::normal(wc_commit.id().clone()));
        assert_eq!(stands_for(&default), None);
        tag(RefTarget::absent());
        assert_eq!(stands_for(&default), Some(feature.clone()));

        // Another workspace whose working copy is the same commit.
        let second_workspace = |present: bool| {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let name = WorkspaceName::new("second");
            let mut tx = repo.start_transaction();
            if present {
                tx.repo_mut()
                    .set_wc_commit(name.to_owned(), wc_commit.id().clone())
                    .unwrap();
            } else {
                pollster::block_on(tx.repo_mut().remove_workspace(name)).unwrap();
            }
            pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
            pollster::block_on(tx.commit("a second workspace")).unwrap();
        };
        second_workspace(true);
        assert_eq!(stands_for(&default), None);
        second_workspace(false);
        assert_eq!(stands_for(&default), Some(feature.clone()));

        // A child, which a view may well not draw. The Trunk lens shows
        // trunk's history and pins the working copy: nothing in what it
        // draws rests on the working copy, and jj would still keep it.
        let child = {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let below = resolve_change_commit(&repo, &wc).unwrap();
            let mut tx = repo.start_transaction();
            let child = write_commit(&mut tx, vec![below.id().clone()], "child of @");
            pollster::block_on(tx.commit("build on the working copy")).unwrap();
            child.id().hex()
        };
        let trunk_view = backend.open_with(root, &SnapshotView::Trunk).unwrap();
        assert!(trunk_view.nodes.iter().any(|n| n.id == wc), "the working copy is pinned");
        assert!(
            !trunk_view.nodes.iter().any(|n| n.parents.contains(&wc)),
            "the view hides the child"
        );
        assert_eq!(trunk_view.working_copy_stands_for, None);
        assert_eq!(stands_for(&default), None);
        backend.abandon_change(root, &child[..12]).unwrap();
        assert_eq!(stands_for(&default), Some(feature.clone()));

        // A description makes it a change of its own.
        backend.describe(root, &wc, "wip: described").unwrap();
        assert_eq!(stands_for(&default), None);
        backend.describe(root, &wc, "").unwrap();
        assert_eq!(stands_for(&default), Some(feature.clone()));

        // An undescribed empty merge is disposable too, and stands for
        // neither of its parents.
        {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let one = resolve_change_commit(&repo, &feature).unwrap();
            let two = resolve_change_commit(&repo, &side).unwrap();
            let mut tx = repo.start_transaction();
            let merge = write_commit(&mut tx, vec![one.id().clone(), two.id().clone()], "");
            pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &merge))
                .unwrap();
            pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
            pollster::block_on(tx.commit("an empty merge as the working copy")).unwrap();
        }
        let merged = backend.open(root).unwrap();
        let wc_node = merged.nodes.iter().find(|n| n.id == merged.working_copy).unwrap();
        assert!(wc_node.is_empty && wc_node.description.is_empty());
        assert_eq!(wc_node.parent_count, 2);
        assert_eq!(merged.working_copy_stands_for, None);
    }

    /// A working copy with edits is work, and one on the root has no
    /// change under it to stand for.
    #[test]
    fn a_working_copy_with_edits_or_on_the_root_stands_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, _repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root = dir.path();
        let backend = test_backend();

        // A new repository: the working copy is empty and undescribed, on
        // the root commit.
        let fresh = backend.open(root).unwrap();
        let wc_node = fresh.nodes.iter().find(|n| n.id == fresh.working_copy).unwrap();
        assert!(wc_node.is_empty && wc_node.description.is_empty());
        assert_eq!(wc_node.parent_count, 1);
        assert_eq!(fresh.working_copy_stands_for, None);
        // No bookmark names a trunk here, so there is no trunk target.
        assert_eq!(fresh.trunk_bookmark, "");
        assert_eq!(fresh.trunk_target, None);

        // One described change up, an empty working copy stands for it.
        std::fs::write(root.join("notes.txt"), "one\n").unwrap();
        let base = backend.refresh(root).unwrap().working_copy;
        backend.describe(root, &base, "base").unwrap();
        backend.new_change(root, &base).unwrap();
        assert_eq!(backend.open(root).unwrap().working_copy_stands_for, Some(base));

        // A file saved into it, and the next refresh, end that.
        std::fs::write(root.join("notes.txt"), "two\n").unwrap();
        let edited = backend.refresh(root).unwrap();
        let wc_node = edited.nodes.iter().find(|n| n.id == edited.working_copy).unwrap();
        assert!(!wc_node.is_empty);
        assert_eq!(edited.working_copy_stands_for, None);
    }

    #[test]
    fn view_lenses_draw_beyond_the_default_set() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();

        // The default view is what plain `open` serves, echoing its lens.
        let default = backend.open(dir.path()).unwrap();
        assert_eq!(default.view, SnapshotView::Workstreams);
        assert!(!default.truncated);

        // `All` covers everything the default drew (this fixture's history
        // is shallow enough to be all-mutable anyway).
        let all = backend.open_with(dir.path(), &SnapshotView::All).unwrap();
        assert_eq!(all.view, SnapshotView::All);
        assert!(!all.truncated);
        for node in &default.nodes {
            assert!(
                all.nodes.iter().any(|n| n.id == node.id),
                "all() lost node {}",
                node.id
            );
        }

        // `Trunk` replaces the default set: trunk history plus the pinned
        // working copy. The side stack disappears; the feature change stops
        // being a row but grounds the working copy as its base — and keeps
        // reading as mutable, since the lens changes nothing about what jj
        // would let you rewrite.
        let trunk = backend.open_with(dir.path(), &SnapshotView::Trunk).unwrap();
        assert_eq!(trunk.view, SnapshotView::Trunk);
        assert!(
            !trunk.nodes.iter().any(|n| n.description == "wip: side experiment"),
            "side stack is not trunk history"
        );
        let wc_node = trunk
            .nodes
            .iter()
            .find(|n| n.id == trunk.working_copy)
            .expect("working copy stays pinned");
        assert_eq!(wc_node.kind, NodeKind::WorkingCopy);
        let feature = trunk
            .nodes
            .iter()
            .find(|n| n.description == "feat: first change")
            .expect("feature grounds the pinned working copy");
        assert_eq!(feature.kind, NodeKind::Mutable);
        assert!(
            trunk.nodes.iter().any(|n| n.description == "release: cut 1.0"),
            "trunk history drawn"
        );

        // Workstream summaries survive lens views (the sidebar still knows
        // the stacks), even when their rows are not drawn.
        assert_eq!(trunk.workstreams.len(), default.workstreams.len());
    }

    #[test]
    fn a_working_copy_on_the_second_parent_of_a_merge_has_a_focus_workstream() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let wc = repo
            .view()
            .get_wc_commit_id(workspace.workspace_name())
            .unwrap();
        let mut tx = repo.start_transaction();
        let first = write_commit(
            &mut tx,
            vec![repo.store().root_commit_id().clone()],
            "first",
        );
        write_commit(&mut tx, vec![first.id().clone(), wc.clone()], "merge");
        pollster::block_on(tx.commit("merge the working copy into another branch")).unwrap();

        let snapshot = test_backend().open(dir.path()).unwrap();
        let active = snapshot
            .workstreams
            .iter()
            .find(|stream| stream.is_active)
            .expect("the working copy has a workstream");
        assert_eq!(active.node_ids.as_slice(), std::slice::from_ref(&snapshot.working_copy));
        let mut grouped: Vec<_> = snapshot
            .workstreams
            .iter()
            .flat_map(|s| &s.node_ids)
            .collect();
        grouped.sort();
        let mut mutable: Vec<_> = snapshot
            .nodes
            .iter()
            .filter(|n| n.kind != NodeKind::Immutable)
            .map(|n| &n.id)
            .collect();
        mutable.sort();
        assert_eq!(grouped, mutable, "each side of the merge belongs to one workstream");
    }

    #[test]
    fn capped_history_keeps_the_working_copy_and_visible_mutability() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let wc = repo
            .view()
            .get_wc_commit_id(workspace.workspace_name())
            .unwrap()
            .clone();
        let mut parent = wc.clone();
        let mut tx = repo.start_transaction();
        // Exactly one All History page, including root and the original
        // working copy. Leave the working copy at the bottom of the stack.
        for n in 2..MAX_VIEW_NODES {
            parent = write_commit(&mut tx, vec![parent], &format!("change {n}"))
                .id()
                .clone();
        }
        let repo = pollster::block_on(tx.commit("grow history above the working copy")).unwrap();
        let backend = test_backend();
        let working = display_id_of(repo.as_ref(), &wc).unwrap();
        let capped = backend.open(dir.path()).unwrap();
        assert!(capped.truncated);
        assert_eq!(capped.working_copy, working);
        assert!(capped
            .nodes
            .iter()
            .any(|node| node.id == working && node.kind == NodeKind::WorkingCopy));
        assert!(capped
            .workstreams
            .iter()
            .any(|stream| stream.is_active && stream.node_ids.contains(&working)));

        let all = backend.open_with(dir.path(), &SnapshotView::All).unwrap();
        assert_eq!(all.nodes.len(), MAX_VIEW_NODES);
        assert!(!all.truncated, "the last commit exactly fits");
        assert!(all
            .nodes
            .iter()
            .filter(|n| n.description.starts_with("change "))
            .all(|n| n.kind == NodeKind::Mutable));

        // A new copy of an old local change crosses the view limit. Its
        // other copy is outside the workstream window, but still ours.
        let original = node_by_description(&all, "change 2");
        let original = resolve_change_commit(&repo, &original.id).unwrap();
        let mut tx = repo.start_transaction();
        let copy = tx
            .repo_mut()
            .new_commit(vec![parent], original.tree())
            .set_change_id(original.change_id().clone())
            .set_description("one more");
        pollster::block_on(copy.write()).unwrap();
        pollster::block_on(tx.commit("exceed the view limit")).unwrap();
        let over = backend.open_with(dir.path(), &SnapshotView::All).unwrap();
        assert!(over.truncated);
        assert!(node_by_description(&over, "one more").diverged_here());
    }

    #[test]
    fn fileset_aliases_apply_to_tracking_and_revsets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        build_colocated_repo(root, &backend);
        write_repo_config(root, "snapshot.auto-track = 'code()'\n[fileset-aliases]\n'code()' = 'glob:\"*.rs\"'");
        std::fs::write(root.join("keep.rs"), "tracked").unwrap();
        std::fs::write(root.join("skip.log"), "local").unwrap();
        backend.refresh(root).unwrap();
        let (workspace, repo) = backend.load_repo_at_head(root).unwrap();
        let matches = |files| {
            let text = format!("@ & files({files})");
            let expr = resolve_revset_text(&workspace, repo.as_ref(), &text).unwrap();
            !collect_revset(expr, repo.as_ref(), 1).unwrap().is_empty()
        };
        assert!(matches("code()"));
        assert!(!matches("\"skip.log\""));
    }

    #[test]
    fn custom_view_answers_revsets_and_refuses_garbage() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();

        let lens = SnapshotView::Custom {
            revset: "bookmarks(exact:\"feature-a\")".into(),
        };
        let custom = backend.open_with(dir.path(), &lens).unwrap();
        assert_eq!(custom.view, lens);
        let feature = custom
            .nodes
            .iter()
            .find(|n| n.description == "feat: first change")
            .expect("revset target drawn");
        assert_eq!(feature.kind, NodeKind::Mutable);
        assert!(
            custom.nodes.iter().any(|n| n.id == custom.working_copy),
            "working copy stays pinned"
        );
        assert!(
            !custom.nodes.iter().any(|n| n.description == "wip: side experiment"),
            "commits outside the revset stay out"
        );

        // Unparseable text refuses with the dedicated error so the UI can
        // render it inline; so does a symbol that fails to resolve.
        let err = backend
            .open_with(
                dir.path(),
                &SnapshotView::Custom { revset: "oops((".into() },
            )
            .unwrap_err();
        assert!(matches!(err, BackendError::RevsetInvalid(_)), "got {err:?}");
        let err = backend
            .open_with(
                dir.path(),
                &SnapshotView::Custom { revset: "no-such-bookmark".into() },
            )
            .unwrap_err();
        assert!(matches!(err, BackendError::RevsetInvalid(_)), "got {err:?}");
    }

    #[test]
    fn bases_link_through_elided_history() {
        // trunk1 ── trunk2 ── trunk3(main) ── wc; old stack on trunk1.
        // trunk2 has no mutable child, so it stays out of the snapshot and
        // trunk3 must reach trunk1 through an elided link.
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let mut tx = repo.start_transaction();

        let trunk1 = write_commit(&mut tx, vec![root_commit_id], "trunk one");
        let trunk2 = write_commit(&mut tx, vec![trunk1.id().clone()], "trunk two");
        let trunk3 = write_commit(&mut tx, vec![trunk2.id().clone()], "trunk three");
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("main"),
            RefTarget::normal(trunk3.id().clone()),
        );
        let wc = write_commit(&mut tx, vec![trunk3.id().clone()], "");
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
        write_commit(&mut tx, vec![trunk1.id().clone()], "wip: old stack");
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up elided history")).unwrap();

        let snapshot = test_backend().open(dir.path()).unwrap();

        let find = |desc: &str| {
            snapshot
                .nodes
                .iter()
                .find(|n| n.description == desc)
                .unwrap_or_else(|| panic!("{desc} present"))
        };
        let t3 = find("trunk three");
        let t1 = find("trunk one");
        assert_eq!(t3.kind, NodeKind::Immutable);
        assert_eq!(t1.kind, NodeKind::Immutable);
        // trunk2 is not drawn anywhere.
        assert!(!snapshot.nodes.iter().any(|n| n.description == "trunk two"));

        // trunk3's direct parent is outside the snapshot, so it carries an
        // elided link to trunk1 instead of a drawn parent.
        assert!(t3.parents.is_empty());
        assert_eq!(t3.elided_parents, vec![t1.id.clone()]);
        // trunk1's parent (the root) is not drawn and nothing visible sits
        // below it: a true terminal elision.
        assert!(t1.parents.is_empty());
        assert!(t1.elided_parents.is_empty());
    }

    #[test]
    fn refresh_sees_new_operations() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let first = test_backend().open(dir.path()).unwrap();

        // Mutate the repo out-of-band, as the CLI would.
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            dir.path(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let mut tx = repo.start_transaction();
        let wc_id = repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap()
            .clone();
        write_commit(&mut tx, vec![wc_id], "feat: stacked on top");
        pollster::block_on(tx.commit("write stacked change")).unwrap();

        let second = test_backend().open(dir.path()).unwrap();
        assert_eq!(second.operations[0].description, "write stacked change");
        assert!(second.nodes.len() > first.nodes.len());
    }

    #[test]
    fn operations_carry_user_and_effects() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();

        // Op 1: two commits, two bookmarks, working copy onto one of them.
        let mut tx = repo.start_transaction();
        let first = write_commit(&mut tx, vec![root_commit_id.clone()], "first change");
        let second = write_commit(&mut tx, vec![root_commit_id], "second change");
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(first.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("temp"), RefTarget::normal(first.id().clone()));
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &first)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        let repo = pollster::block_on(tx.commit("set up bookmarks")).unwrap();

        // Op 2: move a bookmark to a different change, delete one, and move
        // the working copy to a different change.
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("main"),
            RefTarget::normal(second.id().clone()),
        );
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("temp"), RefTarget::absent());
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &second)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        let repo = pollster::block_on(tx.commit("rearrange bookmarks")).unwrap();

        let backend = test_backend();
        assert!(backend.open(dir.path()).unwrap().operations[0].is_current);

        // Op 3: rewrite the bookmarked commit in place (same change id, like
        // a describe). The bookmark and working copy follow the rewrite, but
        // at change granularity nothing moved.
        let mut tx = repo.start_transaction();
        let rewritten = tx
            .repo_mut()
            .rewrite_commit(&second)
            .block_on()
            .set_description("second change, described")
            .write();
        pollster::block_on(rewritten).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("describe the change")).unwrap();

        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations,
            test_backend().open(dir.path()).unwrap().operations
        );
        let find = |desc: &str| {
            snapshot
                .operations
                .iter()
                .find(|op| op.description == desc)
                .unwrap_or_else(|| panic!("operation '{desc}' present"))
        };

        let setup = find("set up bookmarks");
        assert_eq!(setup.user, "test-user@test-host");
        assert!(!setup.is_snapshot);
        let setup_labels: Vec<&str> =
            setup.effects.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(setup_labels, ["main created", "temp created", "working copy moved"]);
        assert_eq!(setup.effects[0].kind, OpEffectKind::Bookmark);
        assert_eq!(setup.effects[2].kind, OpEffectKind::WorkingCopy);
        assert_eq!(setup.more_effects, 0);

        let rearrange = find("rearrange bookmarks");
        let rearrange_labels: Vec<&str> =
            rearrange.effects.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(rearrange_labels, ["main moved", "temp deleted", "working copy moved"]);

        // The in-place rewrite reports no effects: the bookmark and working
        // copy still point at the same change.
        let describe = find("describe the change");
        assert!(describe.effects.is_empty(), "got {:?}", describe.effects);
    }

    #[test]
    fn change_detail_classifies_files_against_parent() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // base: adds two files; child: modifies one, adds one, removes one.
        let base_tree = file_tree(&store, &[("README.md", "hello\n"), ("src/main.rs", "fn main() {}\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
        let child_tree = file_tree(&store, &[("src/lib.rs", "pub fn lib() {}\n"), ("src/main.rs", "fn main() { lib(); }\n")]);
        let child = write_commit_with_tree(&mut tx, vec![base.id().clone()], "child", child_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up file history")).unwrap();

        let snapshot = test_backend().open(dir.path()).unwrap();
        let child_id = snapshot.working_copy.clone();
        let base_id = snapshot
            .nodes
            .iter()
            .find(|n| n.description == "base")
            .unwrap()
            .id
            .clone();

        let detail = test_backend().change_detail(dir.path(), &child_id).unwrap();
        assert_eq!(detail.id, child_id);
        assert!(!detail.truncated);
        let by_path: Vec<(&str, FileStatus)> = detail
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status))
            .collect();
        assert_eq!(
            by_path,
            vec![
                ("README.md", FileStatus::Removed),
                ("src/lib.rs", FileStatus::Added),
                ("src/main.rs", FileStatus::Modified),
            ]
        );
        assert!(detail.files.iter().all(|f| !f.has_conflict));

        // The base commit sits on the empty root tree: everything is an add.
        let base_detail = test_backend().change_detail(dir.path(), &base_id).unwrap();
        assert!(base_detail
            .files
            .iter()
            .all(|f| f.status == FileStatus::Added));
        assert_eq!(base_detail.files.len(), 2);

        // Unknown change ids surface as ChangeMissing, not a generic
        // failure — both unparseable ids and valid prefixes with no match.
        let err = test_backend().change_detail(dir.path(), "not-a-change-id").unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)));
        let err = test_backend()
            .change_detail(dir.path(), "kkkkkkkkkkkkkkkk")
            .unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)));
    }

    #[test]
    fn a_diff_reads_the_operation_that_supplied_its_change_ids() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        build_test_repo(root);
        let backend = test_backend();
        let path = root.join("notes.txt");
        std::fs::write(&path, "first version\n").unwrap();
        let shown = backend.refresh(root).unwrap();
        let change = &shown.working_copy;
        let base = &shown.bookmarks.iter().find(|b| b.is_trunk).unwrap().target;
        let op = &shown.operations[0].id;
        let own_diff = backend.change_diff(root, change).unwrap();
        let comparison = backend.compare_diff(root, base, change).unwrap();

        std::fs::write(&path, "another version\n").unwrap();
        let newer = backend.refresh(root).unwrap();
        assert_eq!(&newer.working_copy, change);
        assert_ne!(backend.change_diff(root, change).unwrap(), own_diff);
        assert_eq!(
            backend
                .diff_at_operation(root, op, None, change, false)
                .unwrap(),
            own_diff
        );
        assert_eq!(
            backend
                .diff_at_operation(root, op, Some(base), change, false)
                .unwrap(),
            comparison
        );
        assert_eq!(
            backend.open(root).unwrap().operations[0].id,
            newer.operations[0].id
        );
    }

    #[test]
    fn ignored_whitespace_only_changes_the_requested_diff() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        build_test_repo(root);
        let backend = test_backend();
        let path = root.join("spacing.rs");
        std::fs::write(&path, "let a = 1;\nlet b = 2;\n").unwrap();
        let base = backend.refresh(root).unwrap().working_copy;
        backend.new_change(root, &base).unwrap();
        std::fs::write(&path, "    let a=1;\nlet b = 3;\n").unwrap();
        let shown = backend.refresh(root).unwrap();
        let id = &shown.working_copy;
        let op = &shown.operations[0].id;
        for from in [None, Some(base.as_str())] {
            let added = |ignore| {
                let diff = backend
                    .diff_at_operation(root, op, from, id, ignore)
                    .unwrap();
                line_texts(&text_hunks(&diff, "spacing.rs")[0], DiffLineKind::Added)
            };
            assert_eq!(added(true), ["let b = 3;"]);
            assert_eq!(added(false), ["    let a=1;", "let b = 3;"]);
        }
    }

    #[test]
    fn hunk_labels_carry_forward_until_the_next_declaration() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        build_test_repo(root);
        let backend = test_backend();
        let path = root.join("table.rs");
        let mut lines: Vec<_> = (0..48).map(|i| format!("    record({i});\n")).collect();
        lines[0] = "fn first() {\n".into();
        lines[22] = "}\n".into();
        // The third hunk starts on this declaration. It labels the fourth hunk.
        lines[23] = "fn second() {\n".into();
        lines[47] = "}\n".into();
        std::fs::write(&path, lines.concat()).unwrap();
        let parent = backend.refresh(root).unwrap().working_copy;
        backend.new_change(root, &parent).unwrap();
        for i in [1, 13, 26, 40] {
            lines[i] = format!("    update({i});\n");
        }
        std::fs::write(path, lines.concat()).unwrap();
        let child = backend.refresh(root).unwrap().working_copy;
        let diff = backend.change_diff(root, &child).unwrap();
        let labels: Vec<_> = text_hunks(&diff, "table.rs")
            .iter()
            .map(|h| h.context.as_deref())
            .collect();
        assert_eq!(
            labels,
            [None, Some("fn first() {"), Some("fn first() {"), Some("fn second() {")]
        );
    }

    #[test]
    fn change_diff_builds_unified_hunks() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_main = "fn main() {\n    let total = sum(1, 2);\n    println!(\"{total}\");\n}\n\nfn sum(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
        let child_main = "fn main() {\n    let total = sum(3, 4);\n    println!(\"{total}\");\n}\n\nfn sum(a: i32, b: i32) -> i32 {\n    a + b\n}\n";

        let base_tree = file_tree(
            &store,
            &[("README.md", "hello\nworld\n"), ("src/main.rs", base_main)],
        );
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
        let child_tree = file_tree(
            &store,
            &[
                ("empty.txt", b"" as &[u8]),
                ("firmware.bin", b"\x00\x01\x02\x03"),
                ("logo.png", b"\x89PNG\x00\x01binary"),
                ("src/main.rs", child_main.as_bytes()),
            ],
        );
        let child = write_commit_with_tree(&mut tx, vec![base.id().clone()], "child", child_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up diff history")).unwrap();

        let snapshot = test_backend().open(dir.path()).unwrap();
        let child_id = snapshot.working_copy.clone();

        let diff = test_backend().change_diff(dir.path(), &child_id).unwrap();
        assert_eq!(diff.id, child_id);
        assert!(!diff.truncated);
        let by_path: Vec<(&str, FileStatus)> = diff
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status))
            .collect();
        assert_eq!(
            by_path,
            vec![
                ("README.md", FileStatus::Removed),
                ("empty.txt", FileStatus::Added),
                ("firmware.bin", FileStatus::Added),
                ("logo.png", FileStatus::Added),
                ("src/main.rs", FileStatus::Modified),
            ]
        );
        let by_path: std::collections::HashMap<&str, &FileDiff> =
            diff.files.iter().map(|f| (f.path.as_str(), f)).collect();

        // A removed text file is one hunk of removed lines from line 1.
        let readme = by_path["README.md"];
        let FileDiffContent::Text {
            hunks, truncated, ..
        } = &readme.content
        else {
            panic!("README.md should diff as text");
        };
        assert!(!truncated);
        assert_eq!(hunks.len(), 1);
        assert_eq!((hunks[0].old_start, hunks[0].new_start), (1, 1));
        assert!(hunks[0]
            .lines
            .iter()
            .all(|l| l.kind == DiffLineKind::Removed));
        let texts: Vec<String> = hunks[0]
            .lines
            .iter()
            .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(texts, vec!["hello", "world"]);

        // An empty added file has no hunks but still diffs as text.
        assert_eq!(
            by_path["empty.txt"].content,
            FileDiffContent::Text {
                gaps: vec![],
                hunks: vec![],
                truncated: false
            }
        );

        // Binary bytes at an image path compare as pictures: the absent
        // old side stays None, the new side inlines its bytes as base64.
        assert_eq!(
            by_path["logo.png"].content,
            FileDiffContent::Image {
                old: None,
                new: Some(ImageContent {
                    mime: "image/png".to_owned(),
                    size: 12,
                    data: Some(
                        base64::engine::general_purpose::STANDARD
                            .encode(b"\x89PNG\x00\x01binary")
                    ),
                }),
            }
        );

        // Null bytes at a non-image path stay binary, reported by size.
        assert_eq!(
            by_path["firmware.bin"].content,
            FileDiffContent::Binary {
                old_size: None,
                new_size: Some(4),
            }
        );

        // The modified file gets context lines around the change and
        // word-level intraline segments on the changed pair.
        let main_rs = by_path["src/main.rs"];
        let FileDiffContent::Text { hunks, .. } = &main_rs.content else {
            panic!("src/main.rs should diff as text");
        };
        assert_eq!(hunks.len(), 1);
        assert_eq!((hunks[0].old_start, hunks[0].new_start), (1, 1));
        let kinds: Vec<DiffLineKind> = hunks[0].lines.iter().map(|l| l.kind).collect();
        assert_eq!(
            kinds,
            vec![
                DiffLineKind::Context,
                DiffLineKind::Removed,
                DiffLineKind::Added,
                DiffLineKind::Context,
                DiffLineKind::Context,
                DiffLineKind::Context,
            ]
        );
        let removed = &hunks[0].lines[1];
        assert!(removed.segments.iter().any(|s| s.changed));
        assert!(removed.segments.iter().any(|s| !s.changed));
        let removed_text: String = removed.segments.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(removed_text, "    let total = sum(1, 2);");
        // The changed pair links to each other; context lines don't pair.
        assert_eq!(hunks[0].lines[1].pair, Some(2));
        assert_eq!(hunks[0].lines[2].pair, Some(1));
        assert!(hunks[0]
            .lines
            .iter()
            .enumerate()
            .all(|(k, l)| l.pair.is_some() == (k == 1 || k == 2)));
        // No segment carries the layout newline.
        assert!(diff.files.iter().all(|f| match &f.content {
            FileDiffContent::Text { hunks, .. } => hunks
                .iter()
                .flat_map(|h| &h.lines)
                .flat_map(|l| &l.segments)
                .all(|s| !s.text.contains('\n')),
            _ => true,
        }));

        let err = test_backend().change_diff(dir.path(), "not-a-change-id").unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)));
    }

    #[test]
    fn evolution_excludes_edits_inherited_from_a_new_parent() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let base = build_colocated_repo(root, &backend);
        std::fs::write(root.join("notes"), "old\n").unwrap();
        let change = backend.refresh(root).unwrap().working_copy;
        backend.describe(root, &change, "notes").unwrap();
        let old = node_by_description(&backend.open(root).unwrap(), "notes")
            .commit_id
            .clone();
        backend.new_change(root, &base).unwrap();
        std::fs::write(root.join("file.txt"), "upstream\n").unwrap();
        let upstream = backend.refresh(root).unwrap().working_copy;
        backend.rebase_change(root, &change, &upstream).unwrap();
        backend.edit_change(root, &change).unwrap();
        assert!(backend
            .interdiff(root, &old, &change)
            .unwrap()
            .files
            .is_empty());
        assert_eq!(
            backend.compare_diff(root, &old, &change).unwrap().files[0].path,
            "file.txt"
        );

        std::fs::write(root.join("notes"), "new\n").unwrap();
        let after = backend.refresh(root).unwrap();
        let new = node_by_description(&after, "notes").commit_id.clone();
        let diff = backend.interdiff(root, &old, &new).unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].path, "notes");
        let op = &after.operations[0].id;
        assert_eq!(
            backend
                .diff_at_operation(root, op, Some(&old), &new, false)
                .unwrap(),
            diff
        );

        // A restore must match that preview, including when another client
        // saved a new version between the preview and the confirmation.
        std::fs::write(root.join("notes"), "just saved\n").unwrap();
        assert!(backend.restore_change_version(root, &new, &old).is_err());
        assert_eq!(
            std::fs::read_to_string(root.join("notes")).unwrap(),
            "just saved\n"
        );
        let current = node_by_description(&backend.refresh(root).unwrap(), "notes")
            .commit_id
            .clone();
        let restored = backend
            .restore_change_version(root, &current, &old)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            "upstream\n"
        );
        assert_eq!(
            std::fs::read_to_string(root.join("notes")).unwrap(),
            "old\n"
        );
        assert!(backend
            .interdiff(root, &old, &restored.target_change.unwrap())
            .unwrap()
            .files
            .is_empty());
    }

    #[test]
    fn compare_diff_spans_the_changes_between_two_revisions() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // base → mid → top: a file added mid-span then edited again, one
        // removed late, one untouched throughout.
        let base_tree = file_tree(&store, &[("keep.txt", "kept\n"), ("notes.md", "alpha\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
        let mid_tree = file_tree(
            &store,
            &[
                ("keep.txt", "kept\n"),
                ("notes.md", "alpha\nbeta\n"),
                ("new.rs", "fn new() {}\n"),
            ],
        );
        let mid = write_commit_with_tree(&mut tx, vec![base.id().clone()], "mid", mid_tree);
        let top_tree = file_tree(&store, &[("keep.txt", "kept\n"), ("new.rs", "fn newer() {}\n")]);
        let top = write_commit_with_tree(&mut tx, vec![mid.id().clone()], "top", top_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &top)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up compare history")).unwrap();

        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();
        let base_id = node_by_description(&snapshot, "base").id.clone();
        let top_id = node_by_description(&snapshot, "top").id.clone();

        // Forward: one diff covering everything between the two trees. The
        // file added mid-span arrives as an add with its final content; the
        // late removal is a removal; the untouched file does not appear.
        let diff = backend.compare_diff(dir.path(), &base_id, &top_id).unwrap();
        assert_eq!(diff.id, top_id);
        assert_eq!(diff.from.as_deref(), Some(base_id.as_str()));
        assert!(!diff.truncated);
        let by_path: Vec<(&str, FileStatus)> =
            diff.files.iter().map(|f| (f.path.as_str(), f.status)).collect();
        assert_eq!(
            by_path,
            vec![("new.rs", FileStatus::Added), ("notes.md", FileStatus::Removed)]
        );
        let FileDiffContent::Text { hunks, .. } = &diff.files[0].content else {
            panic!("new.rs should diff as text");
        };
        let added: String = hunks
            .iter()
            .flat_map(|h| &h.lines)
            .flat_map(|l| &l.segments)
            .map(|s| s.text.as_str())
            .collect();
        assert_eq!(added, "fn newer() {}", "final tree state, not one change's edit");

        // From a descendant the same diff simply reads in reverse.
        let reversed = backend.compare_diff(dir.path(), &top_id, &base_id).unwrap();
        let by_path: Vec<(&str, FileStatus)> = reversed
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.status))
            .collect();
        assert_eq!(
            by_path,
            vec![("new.rs", FileStatus::Removed), ("notes.md", FileStatus::Added)]
        );

        // A change against itself has nothing to show, and unknown ends
        // surface as the usual ChangeMissing.
        let same = backend.compare_diff(dir.path(), &top_id, &top_id).unwrap();
        assert!(same.files.is_empty());
        let err = backend
            .compare_diff(dir.path(), "kkkkkkkkkkkkkkkk", &top_id)
            .unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)));
    }

    fn node_by_description<'a>(snapshot: &'a RepoSnapshot, description: &str) -> &'a GraphNode {
        snapshot
            .nodes
            .iter()
            .find(|n| n.description == description)
            .unwrap_or_else(|| panic!("node \u{201c}{description}\u{201d} present"))
    }

    #[test]
    fn search_history_reports_introductions_not_moves() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // intro adds the token once; shuffle only moves it within the file
        // (same count — the pickaxe must skip it); dup adds a second copy
        // and a file whose *name* carries the token.
        let intro_tree = file_tree(&store, &[("a.rs", "fn alpha() {}\nmagic_token\n")]);
        let intro =
            write_commit_with_tree(&mut tx, vec![root_commit_id], "add the token", intro_tree);
        let shuffle_tree = file_tree(&store, &[("a.rs", "magic_token\nfn alpha() {}\n")]);
        let shuffle =
            write_commit_with_tree(&mut tx, vec![intro.id().clone()], "shuffle lines", shuffle_tree);
        let dup_tree = file_tree(
            &store,
            &[
                ("a.rs", "magic_token\nfn alpha() {}\nmagic_token\n"),
                ("docs/magic_token_notes.md", "notes\n"),
            ],
        );
        let dup =
            write_commit_with_tree(&mut tx, vec![shuffle.id().clone()], "duplicate the token", dup_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &dup)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up search history")).unwrap();

        let backend = test_backend();
        // Matching folds ASCII case both ways.
        let result = backend.search_history(dir.path(), "MAGIC_token").unwrap();
        assert_eq!(result.query, "MAGIC_token");
        assert!(!result.truncated);
        assert!(result.scanned >= 3, "walked the whole history: {}", result.scanned);
        let descriptions: Vec<&str> =
            result.hits.iter().map(|h| h.description.as_str()).collect();
        assert_eq!(
            descriptions,
            vec!["duplicate the token", "add the token"],
            "newest first, pure moves skipped"
        );

        // Hits address changes exactly like snapshot nodes, so jumping works.
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(result.hits[1].id, node_by_description(&snapshot, "add the token").id);

        let dup_hit = &result.hits[0];
        let a = dup_hit.files.iter().find(|f| f.path == "a.rs").unwrap();
        assert_eq!((a.added, a.removed, a.path_match), (2, 1, false));
        let notes = dup_hit
            .files
            .iter()
            .find(|f| f.path == "docs/magic_token_notes.md")
            .unwrap();
        assert!(notes.path_match, "filename matches count as hits");
        let intro_hit = &result.hits[1];
        let a = intro_hit.files.iter().find(|f| f.path == "a.rs").unwrap();
        assert_eq!((a.added, a.removed), (1, 0));

        // A path-only query finds every change touching that file.
        let by_path = backend.search_history(dir.path(), "a.rs").unwrap();
        let descriptions: Vec<&str> =
            by_path.hits.iter().map(|h| h.description.as_str()).collect();
        assert_eq!(
            descriptions,
            vec!["duplicate the token", "shuffle lines", "add the token"]
        );

        // Empty and blank queries answer empty without walking.
        let empty = backend.search_history(dir.path(), "   ").unwrap();
        assert!(empty.hits.is_empty());
        assert_eq!(empty.scanned, 0);
    }

    #[test]
    fn count_occurrences_folds_ascii_case_without_overlap() {
        assert_eq!(count_occurrences_ci(b"aaaa", b"aa"), 2, "non-overlapping");
        assert_eq!(count_occurrences_ci(b"FooBar foobar FOOBAR", b"foobar"), 3);
        assert_eq!(count_occurrences_ci(b"", b"x"), 0);
        assert_eq!(count_occurrences_ci(b"x", b""), 0);
        // Non-ASCII bytes compare exactly; ASCII around them still folds.
        assert_eq!(count_occurrences_ci("Grüße GRüSSE".as_bytes(), "grüße".as_bytes()), 1);
    }

    /// The on-disk working-copy state must track the operation a mutation
    /// created, or the next CLI command would report a stale workspace.
    fn assert_workspace_fresh(root: &Path) {
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            root,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        assert_eq!(workspace.working_copy().operation_id(), repo.op_id());
    }

    #[test]
    fn describe_sets_description_and_keeps_workspace_fresh() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();

        let outcome = backend.describe(dir.path(), &wc_id, "wip: now described").unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, format!("Described {wc_id}"));

        let after = backend.open(dir.path()).unwrap();
        // The change id is stable across the rewrite and stays the working copy.
        assert_eq!(after.working_copy, wc_id);
        let wc_node = node_by_description(&after, "wip: now described");
        assert_eq!(wc_node.id, wc_id);
        assert_eq!(wc_node.kind, NodeKind::WorkingCopy);

        // The mutation is one operation, current, named like the CLI's, and
        // an in-place rewrite reports no bookmark/working-copy effects.
        let op = &after.operations[0];
        assert!(op.description.starts_with("describe commit "));
        assert!(op.is_current);
        assert!(op.effects.is_empty(), "got {:?}", op.effects);
        assert_eq!(
            op.id,
            outcome.operation_id.unwrap(),
            "breadcrumb names the recorded operation"
        );

        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn describe_mid_stack_rebases_descendants() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let wc_commit_before = node_by_description(&before, "").commit_id.clone();

        backend.describe(dir.path(), &feature_id, "feat: renamed").unwrap();

        let after = backend.open(dir.path()).unwrap();
        let feature = node_by_description(&after, "feat: renamed");
        assert_eq!(feature.id, feature_id);

        // The working copy rebased onto the rewritten parent: same change,
        // new commit, parent link intact.
        let wc_node = after
            .nodes
            .iter()
            .find(|n| n.id == after.working_copy)
            .expect("working copy present");
        assert_ne!(wc_node.commit_id, wc_commit_before);
        assert_eq!(wc_node.parents, vec![feature_id.clone()]);

        // The bookmark followed the rewrite (same change → no move effect).
        let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
        assert_eq!(bookmark.target, feature_id);
        assert!(after.operations[0].effects.is_empty());

        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn describe_refuses_immutable_and_unknown_changes() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();

        // Trunk is immutable under the default aliases.
        let trunk_id = node_by_description(&snapshot, "release: cut 1.0").id.clone();
        let err = backend.describe(dir.path(), &trunk_id, "rewrite trunk").unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)));

        // The root change id resolves but is always immutable.
        let err = backend.describe(dir.path(), "zzzzzzzz", "ghost").unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)));

        let err = backend
            .describe(dir.path(), "kkkkkkkkkkkkkkkk", "ghost")
            .unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)));

        // Nothing was recorded.
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations[0].description, "set up test stack");
    }

    #[test]
    fn describe_with_same_description_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();
        let wc_id = snapshot.working_copy.clone();

        backend.describe(dir.path(), &wc_id, "wip: stable text").unwrap();
        let described = backend.open(dir.path()).unwrap();

        let outcome = backend.describe(dir.path(), &wc_id, "wip: stable text").unwrap();
        assert!(outcome.operation_id.is_none());
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations.len(), described.operations.len());
    }

    /// Materializes the current working-copy commit on disk so the
    /// workspace state matches the repo head, like a CLI checkout would.
    fn check_out_working_copy(root: &Path) {
        let settings = test_settings();
        let mut workspace = load_workspace(
            &settings,
            root,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let wc_id = repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap()
            .clone();
        let commit = repo.store().get_commit(&wc_id).unwrap();
        pollster::block_on(workspace.check_out(repo.op_id().clone(), None, &commit)).unwrap();
    }

    #[test]
    fn new_change_starts_empty_working_copy_even_on_immutable_parents() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let old_wc = before.working_copy.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();

        // Trunk is immutable; starting a new change on it is still allowed —
        // nothing is rewritten.
        let outcome = backend.new_change(dir.path(), &trunk_id).unwrap();
        assert!(outcome.operation_id.is_some());

        let after = backend.open(dir.path()).unwrap();
        let new_wc = after.working_copy.clone();
        assert_ne!(new_wc, old_wc);
        assert_eq!(outcome.target_change.as_deref(), Some(new_wc.as_str()));
        assert_eq!(outcome.summary, format!("Started {new_wc} on {trunk_id}"));

        let wc_node = after.nodes.iter().find(|n| n.id == new_wc).unwrap();
        assert_eq!(wc_node.kind, NodeKind::WorkingCopy);
        assert_eq!(wc_node.parents, vec![trunk_id]);
        assert!(wc_node.is_empty);
        assert!(wc_node.description.is_empty());

        // The old working copy was empty and undescribed — discardable, so
        // moving away abandoned it, like the CLI.
        assert!(!after.nodes.iter().any(|n| n.id == old_wc));

        assert_eq!(after.operations[0].description, "new empty commit");
        assert!(after.operations[0].is_current);
        assert_workspace_fresh(dir.path());
    }

    /// A feature branch that trunk has moved past, in a colocated
    /// repository, with an empty working copy on the branch:
    ///
    /// ```text
    /// first ── shared ── feature work (feature) ── @
    ///               └── trunk moves on (main)
    /// ```
    ///
    /// `shared` holds `base`, and each side changes its own files on top.
    /// Answers the ids of the feature change and of trunk's.
    fn branch_behind_trunk(
        root: &Path,
        backend: &JjBackend,
        base: &[(&str, &str)],
        ours: &[(&str, &str)],
        theirs: &[(&str, &str)],
    ) -> (String, String) {
        let first = build_colocated_repo(root, backend);
        let (shared, _) = record_change(root, backend, &first, "shared", base);
        backend.move_bookmark(root, "main", &shared).unwrap();
        let (feature, _) = record_change(root, backend, &shared, "feature work", ours);
        backend.create_bookmark(root, "feature", &feature).unwrap();
        let (trunk, _) = record_change(root, backend, &shared, "trunk moves on", theirs);
        backend.move_bookmark(root, "main", &trunk).unwrap();
        backend.new_change(root, &feature).unwrap();
        (feature, trunk)
    }

    /// `branch_behind_trunk` whose two sides touch different files.
    fn clean_branch_behind_trunk(root: &Path, backend: &JjBackend) -> (String, String) {
        branch_behind_trunk(
            root,
            backend,
            &[("base.txt", "base\n")],
            &[("feature.txt", "f\n")],
            &[("trunk.txt", "t\n")],
        )
    }

    const MERGE_MESSAGE: &str = "Merge branch 'main' into feature";

    /// A request for a merge of `parents` and nothing else.
    fn merge_of(parents: &[String]) -> NewMergeRequest<'_> {
        NewMergeRequest {
            parents,
            description: MERGE_MESSAGE,
            move_bookmarks: &[],
        }
    }

    fn node_with_id<'a>(snapshot: &'a RepoSnapshot, id: &str) -> &'a GraphNode {
        snapshot
            .nodes
            .iter()
            .find(|n| n.id == id)
            .unwrap_or_else(|| panic!("no node {id}"))
    }

    /// The case the action is for: a mutable branch tip and immutable
    /// trunk. The merge has both as parents in the order given and the
    /// description it was given, and it is finished: the working copy is a
    /// new empty change on top of it. All of it is one operation, and
    /// neither parent is rewritten.
    #[test]
    fn a_clean_merge_is_finished_and_a_new_working_copy_sits_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let before = backend.open(root).unwrap();
        let old_wc = before.working_copy.clone();
        assert_eq!(node_with_id(&before, &feature).kind, NodeKind::Mutable);
        assert_eq!(node_with_id(&before, &trunk).kind, NodeKind::Immutable);

        let parents = [feature.clone(), trunk.clone()];
        let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
        let merge = outcome.target_change.clone().expect("the outcome names the merge");
        assert_eq!(outcome.summary, format!("Started merge {merge} on {feature} and {trunk}"));

        let after = backend.open(root).unwrap();
        let node = node_with_id(&after, &merge);
        assert_eq!(node.parents, parents, "both parents, in the order given");
        assert_eq!(node.parent_count, 2);
        assert_eq!(node.description, MERGE_MESSAGE);
        assert_eq!(node.kind, NodeKind::Mutable);
        assert!(!node.has_conflict);
        assert!(node.is_empty, "what the parents bring is not a change of the merge's own");
        for parent in &parents {
            assert_eq!(
                node_with_id(&after, parent).commit_id,
                node_with_id(&before, parent).commit_id,
                "nothing is rewritten"
            );
        }

        // The working copy is a new empty change on the merge. The one it
        // left was empty and undescribed, so it is gone, as after `jj new`.
        let wc = node_with_id(&after, &after.working_copy);
        assert_ne!(wc.id, merge);
        assert_eq!(wc.kind, NodeKind::WorkingCopy);
        assert_eq!(wc.parents, vec![merge.clone()]);
        assert!(wc.is_empty && wc.description.is_empty());
        assert_eq!(after.working_copy_stands_for.as_deref(), Some(merge.as_str()));
        assert!(!after.nodes.iter().any(|n| n.id == old_wc));
        // Both sides' files are on disk.
        for file in ["base.txt", "feature.txt", "trunk.txt"] {
            assert!(root.join(file).exists(), "{file} is checked out");
        }

        // The merge sits on the branch's chain, in the working copy's
        // workstream.
        let active = after.workstreams.iter().find(|w| w.is_active).unwrap();
        assert_eq!(active.node_ids, [wc.id.clone(), merge.clone(), feature.clone()]);
        assert_eq!(active.bookmark.as_deref(), Some("feature"));

        // One operation.
        assert_eq!(after.operations[0].description, "new merge commit");
        assert_eq!(Some(&after.operations[0].id), outcome.operation_id.as_ref());
        assert_eq!(after.operations[1].id, before.operations[0].id);
        assert_workspace_fresh(root);
    }

    /// Both sides changed the same line: the merge is made all the same,
    /// holds the conflict, and is itself the working copy, where it can be
    /// resolved.
    #[test]
    fn a_merge_of_overlapping_edits_holds_the_conflict_and_is_the_working_copy() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = branch_behind_trunk(
            root,
            &backend,
            &[("notes.txt", "one\n")],
            &[("notes.txt", "ours\n")],
            &[("notes.txt", "theirs\n")],
        );
        let before = backend.open(root).unwrap();

        let parents = [feature.clone(), trunk.clone()];
        let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
        let merge = outcome.target_change.clone().unwrap();
        assert_eq!(
            outcome.summary,
            format!("Started merge {merge} on {feature} and {trunk}, with conflicts")
        );

        let after = backend.open(root).unwrap();
        assert_eq!(after.working_copy, merge, "the merge is the working copy");
        let node = node_with_id(&after, &merge);
        assert_eq!(node.kind, NodeKind::WorkingCopy);
        assert_eq!(node.parents, parents);
        assert_eq!(node.description, MERGE_MESSAGE);
        assert!(node.has_conflict);
        assert!(!after.nodes.iter().any(|n| n.parents.contains(&merge)), "nothing on top of it");
        assert_eq!(after.working_copy_stands_for, None);
        let item = after
            .conflicts
            .iter()
            .find(|c| c.node_id.as_deref() == Some(merge.as_str()))
            .expect("the conflict is listed");
        assert_eq!(item.paths, ["notes.txt"]);
        let on_disk = std::fs::read_to_string(root.join("notes.txt")).unwrap();
        assert!(on_disk.contains("<<<<<<<"), "markers are in the file: {on_disk}");

        assert_eq!(after.operations[0].description, "new merge commit");
        assert_eq!(after.operations[1].id, before.operations[0].id);
        assert_workspace_fresh(root);
    }

    /// The first parent's bookmark moves onto the merge in the operation
    /// that makes it, so reverting that one operation takes the merge away
    /// and puts the bookmark and the working copy back.
    #[test]
    fn the_bookmark_moves_onto_the_merge_and_one_revert_puts_everything_back() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let before = backend.open(root).unwrap();
        let target_of = |snapshot: &RepoSnapshot, name: &str| {
            snapshot.bookmarks.iter().find(|b| b.name == name).unwrap().target.clone()
        };

        let parents = [feature.clone(), trunk.clone()];
        // Named twice, moved once.
        let moved = [" feature".to_owned(), "feature".to_owned()];
        let request = NewMergeRequest {
            move_bookmarks: &moved,
            ..merge_of(&parents)
        };
        let outcome = backend.new_merge_change(root, &request).unwrap();
        let merge = outcome.target_change.clone().unwrap();
        assert_eq!(
            outcome.summary,
            format!("Started merge {merge} on {feature} and {trunk}, moved feature")
        );

        let after = backend.open(root).unwrap();
        assert_eq!(target_of(&after, "feature"), merge);
        assert_eq!(node_with_id(&after, &merge).bookmarks, ["feature"]);
        assert!(node_with_id(&after, &feature).bookmarks.is_empty());
        assert_eq!(target_of(&after, "main"), trunk, "trunk's bookmark stays");
        assert_eq!(after.operations[1].id, before.operations[0].id, "one operation");
        let effects: Vec<&str> = after.operations[0]
            .effects
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert!(effects.contains(&"feature moved"), "{effects:?}");
        assert!(effects.contains(&"working copy moved"), "{effects:?}");

        let op = outcome.operation_id.unwrap();
        backend.revert_operation(root, &op).unwrap();
        let reverted = backend.open(root).unwrap();
        assert!(!reverted.nodes.iter().any(|n| n.id == merge), "the merge is gone");
        assert!(!reverted.nodes.iter().any(|n| n.parent_count > 1));
        assert_eq!(target_of(&reverted, "feature"), feature);
        assert_eq!(reverted.working_copy, before.working_copy);
        let wc = node_with_id(&reverted, &reverted.working_copy);
        assert_eq!(wc.parents, vec![feature.clone()]);
        assert!(!root.join("trunk.txt").exists(), "trunk's file is off the disk again");
        assert_workspace_fresh(root);
    }

    /// Several branches into one change: every parent is kept, in the
    /// order they were named, whichever of them is trunk.
    #[test]
    fn a_merge_of_three_keeps_every_parent_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let shared = {
            let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
            node_by_description(&snapshot, "shared").id.clone()
        };
        let (side, _) = record_change(root, &backend, &shared, "side", &[("side.txt", "s\n")]);

        let parents = [trunk.clone(), side.clone(), feature.clone()];
        let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
        let merge = outcome.target_change.clone().unwrap();
        assert_eq!(
            outcome.summary,
            format!("Started merge {merge} on {trunk}, {side} and {feature}")
        );

        let after = backend.open(root).unwrap();
        let node = node_with_id(&after, &merge);
        assert_eq!(node.parents, parents);
        assert_eq!(node.parent_count, 3);
        assert!(!node.has_conflict);
        for file in ["base.txt", "feature.txt", "trunk.txt", "side.txt"] {
            assert!(root.join(file).exists(), "{file} is checked out");
        }
    }

    /// Parents that are in one another's history are both kept, in order,
    /// as `jj new` keeps them. A branch with no commits of its own, behind
    /// trunk, gets its merge commit that way.
    #[test]
    fn parents_in_one_anothers_history_are_both_kept() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let shared = {
            let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
            node_by_description(&snapshot, "shared").id.clone()
        };
        backend.create_bookmark(root, "stale", &shared).unwrap();

        let parents = [shared.clone(), trunk.clone()];
        let moved = ["stale".to_owned()];
        let request = NewMergeRequest {
            move_bookmarks: &moved,
            ..merge_of(&parents)
        };
        let outcome = backend.new_merge_change(root, &request).unwrap();
        let merge = outcome.target_change.clone().unwrap();

        let after = backend.open(root).unwrap();
        let node = node_with_id(&after, &merge);
        assert_eq!(node.parents, parents);
        assert_eq!(node.parent_count, 2);
        assert!(node.is_empty && !node.has_conflict);
        let stale = after.bookmarks.iter().find(|b| b.name == "stale").unwrap();
        assert_eq!(stale.target, merge);

        // The other way round: a parent the first already holds.
        let parents = [trunk, shared];
        let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
        let merge = outcome.target_change.unwrap();
        let after = backend.open(root).unwrap();
        assert_eq!(node_with_id(&after, &merge).parents, parents);
    }

    /// What would not be a merge, or would move a bookmark from somewhere
    /// it is not, is refused before anything is made: no operation, no
    /// merge, every bookmark where it was.
    #[test]
    fn a_merge_that_cannot_be_what_was_asked_is_refused_with_nothing_made() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let feature_commit = {
            let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
            node_with_id(&snapshot, &feature).commit_id.clone()
        };
        // A bookmark torn between the branch and trunk, as two fetches
        // can leave one.
        {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let ours = resolve_change_commit(&repo, &feature).unwrap();
            let theirs = resolve_change_commit(&repo, &trunk).unwrap();
            let mut tx = repo.start_transaction();
            tx.repo_mut().set_local_bookmark_target(
                RefName::new("torn"),
                RefTarget::from_legacy_form([], [ours.id().clone(), theirs.id().clone()]),
            );
            pollster::block_on(tx.commit("tear a bookmark")).unwrap();
        }
        let before = backend.open(root).unwrap();
        let root_id = {
            let (_workspace, repo) = backend.load_repo_at_head(root).unwrap();
            let root_commit = repo.store().root_commit().block_on();
            node_id(repo.as_ref(), &root_commit)
        };

        let refused = |parents: &[&str], bookmarks: &[&str]| {
            let parents: Vec<String> = parents.iter().map(|p| (*p).to_owned()).collect();
            let bookmarks: Vec<String> = bookmarks.iter().map(|b| (*b).to_owned()).collect();
            let request = NewMergeRequest {
                move_bookmarks: &bookmarks,
                ..merge_of(&parents)
            };
            let err = backend.new_merge_change(root, &request).unwrap_err();
            let after = backend.open(root).unwrap();
            assert_eq!(after.operations[0].id, before.operations[0].id, "{err}: recorded nothing");
            assert_eq!(after.nodes, before.nodes, "{err}: made nothing");
            assert_eq!(after.bookmarks, before.bookmarks, "{err}: moved nothing");
            err
        };
        let reason = |err: BackendError| match err {
            BackendError::MutationFailed(reason) => reason,
            other => panic!("refused another way: {other:?}"),
        };

        // Not a merge.
        assert_eq!(reason(refused(&[], &[])), "a merge needs at least two parents");
        assert_eq!(reason(refused(&[&feature], &[])), "a merge needs at least two parents");
        // The same commit twice, under one name or two.
        assert_eq!(
            reason(refused(&[&feature, &feature], &[])),
            format!("{feature} is named twice; a merge takes each parent once")
        );
        assert_eq!(
            reason(refused(&[&feature, &trunk, &feature_commit], &[])),
            format!("{feature_commit} is named twice; a merge takes each parent once")
        );
        // The root commit.
        assert_eq!(
            reason(refused(&[&feature, &root_id], &[])),
            "the root commit cannot be a parent of a merge"
        );
        // A change that is not there.
        let missing = refused(&[&feature, "kkkkkkkkkkkk"], &[]);
        assert!(matches!(missing, BackendError::ChangeMissing(_)), "got {missing:?}");

        // A bookmark that is not on the first parent is never moved
        // sideways; one that is torn, or not a bookmark here, is not moved
        // at all.
        assert_eq!(
            reason(refused(&[&feature, &trunk], &["main"])),
            format!("main is no longer on {feature}")
        );
        assert_eq!(
            reason(refused(&[&feature, &trunk], &["feature", "main"])),
            format!("main is no longer on {feature}"),
            "one bookmark that cannot move stops the ones that can"
        );
        assert_eq!(
            reason(refused(&[&feature, &trunk], &["torn"])),
            "bookmark \u{201c}torn\u{201d} is conflicted; repoint it before moving it onto a merge"
        );
        let missing = refused(&[&feature, &trunk], &["nowhere"]);
        assert!(matches!(missing, BackendError::BookmarkMissing(_)), "got {missing:?}");
    }

    /// A file saved just before the merge is made is not lost with the
    /// working copy the merge leaves: the sync records it there first, and
    /// work in progress stays in its own change, off the branch's line.
    #[test]
    fn a_file_saved_just_before_the_merge_stays_in_its_own_change() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let wc = backend.open(root).unwrap().working_copy;

        std::fs::write(root.join("notes.txt"), "saved in the meantime\n").unwrap();
        let parents = [feature.clone(), trunk];
        let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
        let merge = outcome.target_change.unwrap();

        let made = backend.open(root).unwrap();
        assert_eq!(node_with_id(&made, &merge).parents, parents);
        let work = node_with_id(&made, &wc);
        assert_eq!(work.kind, NodeKind::Mutable);
        assert_eq!(work.parents, vec![feature]);
        let detail = backend.change_detail(root, &wc).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, ["notes.txt"]);
        assert!(!root.join("notes.txt").exists(), "it left the disk with its change");
    }

    /// jj abandons the working copy it leaves only when nothing rests on
    /// it. Picked as a parent, the working copy has the merge on it by the
    /// time jj looks, so it stays: with its edits, or as the empty
    /// undescribed commit it was.
    #[test]
    fn a_working_copy_picked_as_a_parent_stays_under_the_merge() {
        for edited in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let backend = test_backend();
            let root = dir.path();
            let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
            if edited {
                std::fs::write(root.join("wip.txt"), "work in progress\n").unwrap();
            }
            let wc = backend.refresh(root).unwrap().working_copy;

            let parents = [wc.clone(), trunk.clone()];
            let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
            let merge = outcome.target_change.unwrap();

            let after = backend.open(root).unwrap();
            assert_eq!(node_with_id(&after, &merge).parents, parents);
            let kept = node_with_id(&after, &wc);
            assert_eq!(kept.kind, NodeKind::Mutable);
            assert_eq!(kept.is_empty, !edited);
            assert!(kept.description.is_empty());
            assert_eq!(kept.parents, vec![feature.clone()]);
            assert_eq!(root.join("wip.txt").exists(), edited, "the merge holds what it held");
            assert_eq!(node_with_id(&after, &after.working_copy).parents, vec![merge]);
        }
    }

    /// A branch whose history already has a merge of trunk in it gets the
    /// next one the same way, and stays one workstream.
    #[test]
    fn merging_trunk_a_second_time_keeps_the_branch_one_workstream() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let moved = ["feature".to_owned()];
        let parents = [feature.clone(), trunk.clone()];
        let request = NewMergeRequest {
            move_bookmarks: &moved,
            ..merge_of(&parents)
        };
        let first_merge = backend.new_merge_change(root, &request).unwrap().target_change.unwrap();

        // Trunk moves on again.
        let files = [("later.txt", "l\n")];
        let (later, _) = record_change(root, &backend, &trunk, "trunk again", &files);
        backend.move_bookmark(root, "main", &later).unwrap();
        backend.new_change(root, &first_merge).unwrap();

        let parents = [first_merge.clone(), later.clone()];
        let request = NewMergeRequest {
            move_bookmarks: &moved,
            ..merge_of(&parents)
        };
        let second_merge = backend.new_merge_change(root, &request).unwrap().target_change.unwrap();

        let after = backend.open(root).unwrap();
        assert_eq!(node_with_id(&after, &second_merge).parents, parents);
        // Neither merge is in trunk's history, so both are still the
        // branch's own work: its line is one workstream, from the working
        // copy down to the branch's first change, and it is level with
        // trunk again.
        let active = after.workstreams.iter().find(|w| w.is_active).unwrap();
        assert_eq!(
            active.node_ids,
            [after.working_copy.clone(), second_merge.clone(), first_merge, feature]
        );
        assert_eq!(active.bookmark.as_deref(), Some("feature"));
        assert_eq!(active.behind_trunk, 0);
        let bookmark = after.bookmarks.iter().find(|b| b.name == "feature").unwrap();
        assert_eq!(bookmark.target, second_merge);
    }

    /// In a colocated repository git's HEAD is the working copy's parent.
    /// After a clean merge that is the merge, with nothing for git to
    /// report as staged or changed; after a conflicted one, the merge is
    /// the working copy and HEAD is its first parent.
    #[test]
    fn git_head_is_a_clean_merge_and_the_first_parent_of_a_conflicted_one() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        let parents = [feature.clone(), trunk.clone()];
        let merge = backend
            .new_merge_change(root, &merge_of(&parents))
            .unwrap()
            .target_change
            .unwrap();
        assert_eq!(git(root, &["rev-parse", "HEAD"]), resolved_commit_id(root, &merge));
        assert_eq!(git(root, &["rev-parse", "HEAD^1"]), resolved_commit_id(root, &feature));
        assert_eq!(git(root, &["rev-parse", "HEAD^2"]), resolved_commit_id(root, &trunk));
        assert_eq!(git(root, &["log", "-1", "--format=%s"]), MERGE_MESSAGE);
        // (This fixture has no `.jj/.gitignore`, which the jj CLI writes.)
        let status = git(root, &["status", "--porcelain"]);
        let reported: Vec<&str> = status.lines().filter(|line| *line != "?? .jj/").collect();
        assert!(reported.is_empty(), "git has something to report: {reported:?}");

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (feature, trunk) = branch_behind_trunk(
            root,
            &backend,
            &[("notes.txt", "one\n")],
            &[("notes.txt", "ours\n")],
            &[("notes.txt", "theirs\n")],
        );
        let parents = [feature.clone(), trunk];
        let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
        assert!(outcome.summary.ends_with(", with conflicts"), "{}", outcome.summary);
        assert_eq!(git(root, &["rev-parse", "HEAD"]), resolved_commit_id(root, &feature));
    }

    /// The whole road to the remote, against a bare one: the branch is
    /// published, trunk has moved, the merge is made with the bookmark on
    /// it. Push refuses it while it has no description. Described, it is
    /// pushed, and the remote's branch is a merge whose first parent is
    /// the tip that was published before and whose second is trunk's
    /// commit.
    #[test]
    fn a_described_merge_is_pushed_onto_the_tip_that_was_published() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        add_bare_origin(root, bare.path());
        let names = ["main".to_owned(), "feature".to_owned()];
        backend.push_bookmarks(root, &names, None).unwrap();
        let published = bare_branch(bare.path(), "feature").unwrap();
        let remote_trunk = bare_branch(bare.path(), "main").unwrap();
        let feature_bookmark = || bookmark_named(root, &backend, "feature");

        let parents = [feature.clone(), trunk.clone()];
        let moved = ["feature".to_owned()];
        let request = NewMergeRequest {
            description: "",
            move_bookmarks: &moved,
            ..merge_of(&parents)
        };
        let merge = backend.new_merge_change(root, &request).unwrap().target_change.unwrap();
        assert_eq!(feature_bookmark().sync, SyncState::Ahead, "the push is there to offer");
        assert!(!feature_bookmark().remote_has_unmerged);

        let err = backend
            .push_bookmarks(root, &["feature".into()], None)
            .unwrap_err();
        assert!(err.to_string().contains("has no description"), "{err}");
        assert_eq!(bare_branch(bare.path(), "feature").unwrap(), published);

        backend.describe(root, &merge, MERGE_MESSAGE).unwrap();
        backend.push_bookmarks(root, &["feature".into()], None).unwrap();
        let pushed = bare_branch(bare.path(), "feature").unwrap();
        assert_eq!(pushed, resolved_commit_id(root, &merge));
        assert_eq!(git(bare.path(), &["rev-parse", "feature^1"]), published);
        assert_eq!(git(bare.path(), &["rev-parse", "feature^2"]), remote_trunk);
        assert_eq!(git(bare.path(), &["log", "-1", "--format=%s", "feature"]), MERGE_MESSAGE);
        assert_eq!(feature_bookmark().sync, SyncState::Synced);
    }

    #[test]
    fn edit_moves_the_working_copy() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let old_wc = before.working_copy.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        let outcome = backend.edit_change(dir.path(), &feature_id).unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, format!("Editing {feature_id}"));
        assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.working_copy, feature_id);
        let feature = node_by_description(&after, "feat: first change");
        assert_eq!(feature.kind, NodeKind::WorkingCopy);
        // The discardable old working copy was abandoned on the way out.
        assert!(!after.nodes.iter().any(|n| n.id == old_wc));
        assert!(after.operations[0]
            .description
            .starts_with("edit commit "));
        assert_workspace_fresh(dir.path());

        // Editing the change you are already on is a no-op.
        let outcome = backend.edit_change(dir.path(), &feature_id).unwrap();
        assert!(outcome.operation_id.is_none());

        // Immutable changes refuse, like the CLI.
        let trunk_id = node_by_description(&after, "release: cut 1.0").id.clone();
        let err = backend.edit_change(dir.path(), &trunk_id).unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)));
    }

    #[test]
    fn abandon_mid_stack_rebases_descendants_and_deletes_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();

        let outcome = backend.abandon_change(dir.path(), &feature_id).unwrap();
        assert_eq!(outcome.summary, format!("Abandoned {feature_id}"));
        assert_eq!(outcome.target_change.as_deref(), Some(trunk_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        // The change is gone; its child (the working copy) rebased onto trunk.
        assert!(!after.nodes.iter().any(|n| n.id == feature_id));
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.parents, vec![trunk_id]);
        // Its bookmark is deleted, not silently retargeted.
        assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
        assert!(after.operations[0]
            .description
            .starts_with("abandon commit "));
        let labels: Vec<&str> = after.operations[0]
            .effects
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert!(labels.contains(&"feature-a deleted"), "got {labels:?}");
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn abandon_of_working_copy_respawns_on_parent() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        let outcome = backend.abandon_change(dir.path(), &wc_id).unwrap();
        assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        assert_ne!(after.working_copy, wc_id);
        let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
        assert_eq!(wc_node.parents, vec![feature_id]);
        assert!(wc_node.is_empty);
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn abandon_changes_sweeps_a_chain_as_one_operation() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
        let wc_commit = before
            .nodes
            .iter()
            .find(|n| n.id == wc_id)
            .unwrap()
            .commit_id
            .clone();
        let op_count = before.operations.len();

        // Oldest-first on purpose: the op description quotes the
        // topologically newest commit regardless of call order (probed
        // against jj 0.41).
        let outcome = backend
            .abandon_changes(dir.path(), &[feature_id.clone(), wc_id.clone()])
            .unwrap();
        assert_eq!(outcome.summary, format!("Abandoned {feature_id}, {wc_id}"));
        assert_eq!(outcome.target_change.as_deref(), Some(trunk_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        assert!(!after.nodes.iter().any(|n| n.id == feature_id));
        // One operation swept the chain, described like the CLI.
        assert_eq!(after.operations.len(), op_count + 1);
        let description = &after.operations[0].description;
        let quoted = description
            .strip_prefix("abandon commit ")
            .unwrap_or_else(|| panic!("unexpected op description {description:?}"));
        assert!(quoted.starts_with(&wc_commit), "got {description:?}");
        assert!(description.ends_with(" and 1 more"), "got {description:?}");
        // The bookmark on the abandoned change is deleted, and a fresh
        // working copy respawned on the nearest surviving ancestor.
        assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
        assert_ne!(after.working_copy, wc_id);
        let wc_node = after
            .nodes
            .iter()
            .find(|n| n.id == after.working_copy)
            .unwrap();
        assert_eq!(wc_node.parents, vec![trunk_id.clone()]);
        assert_workspace_fresh(dir.path());

        // Refusals record nothing: an empty list is a stale plan, and an
        // immutable member refuses the whole sweep.
        let err = backend.abandon_changes(dir.path(), &[]).unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)));
        let err = backend
            .abandon_changes(dir.path(), std::slice::from_ref(&trunk_id))
            .unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)));
        let unchanged = backend.open(dir.path()).unwrap();
        assert_eq!(unchanged.operations.len(), op_count + 1);

        // Duplicates collapse like the CLI's revset union: the same change
        // twice is one abandon with the single-form description.
        let side_id = node_by_description(&unchanged, "wip: side experiment")
            .id
            .clone();
        let stale = backend
            .abandon_at_operation(
                dir.path(),
                std::slice::from_ref(&side_id),
                Some(&before.operations[0].id),
            )
            .unwrap_err();
        assert!(stale.to_string().contains("check the selection again"));
        assert_eq!(
            backend.open(dir.path()).unwrap().operations,
            unchanged.operations
        );
        let outcome = backend
            .abandon_changes(dir.path(), &[side_id.clone(), side_id.clone()])
            .unwrap();
        assert_eq!(outcome.summary, format!("Abandoned {side_id}"));
        let final_snapshot = backend.open(dir.path()).unwrap();
        assert!(final_snapshot.operations[0]
            .description
            .starts_with("abandon commit "));
        assert!(!final_snapshot.operations[0].description.contains(" more"));
    }

    #[test]
    fn squash_changes_keeps_the_root_the_tip_tree_and_all_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        build_test_repo(path);
        let backend = test_backend();
        let before = backend.open(path).unwrap();
        let root = node_by_description(&before, "feat: first change")
            .id
            .clone();
        let middle = before.working_copy;
        std::fs::write(path.join("notes"), "first").unwrap();
        backend.describe(path, &middle, "middle").unwrap();
        backend.create_bookmark(path, "middle", &middle).unwrap();
        let tip = backend
            .new_change(path, &middle)
            .unwrap()
            .target_change
            .unwrap();
        std::fs::write(path.join("notes"), "last").unwrap();
        backend.describe(path, &tip, "tip").unwrap();
        backend.create_bookmark(path, "top", &tip).unwrap();
        let stack = backend.open(path).unwrap();
        let squash = |ids: &[String], op: &str| backend.squash_changes(path, ids, Some(op));
        let ids = [tip.clone(), middle.clone()];
        let op = &stack.operations[0].id;
        assert!(squash(&ids, &before.operations[0].id).is_err());
        assert!(squash(&[tip.clone(), root.clone()], op).is_err());
        assert!(squash(&[], op).is_err());
        assert_eq!(squash(&ids, op).unwrap().target_change, Some(root.clone()));
        let after = backend.open(path).unwrap();
        assert_eq!(after.operations.len(), stack.operations.len() + 1);
        let combined = node_by_description(&after, "feat: first change\n\nmiddle\n\ntip");
        assert_eq!(combined.id, root);
        for name in ["feature-a", "middle", "top"] {
            assert!(combined.bookmarks.iter().any(|b| b == name));
        }
        assert_eq!(std::fs::read(path.join("notes")).unwrap(), b"last");
        assert_eq!(
            after
                .nodes
                .iter()
                .find(|n| n.id == after.working_copy)
                .unwrap()
                .parents,
            [root]
        );
        backend.undo(path).unwrap();
        assert_eq!(backend.open(path).unwrap().nodes, stack.nodes);
    }

    #[test]
    fn squash_folds_change_into_parent() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
        let child_tree = file_tree(&store, &[("a.txt", "two\n"), ("b.txt", "bee\n")]);
        let child =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "fix: tweak", child_tree);
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("topic"),
            RefTarget::normal(child.id().clone()),
        );
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up squash stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let child_id = before.working_copy.clone();
        let base_id = node_by_description(&before, "feat: base work").id.clone();

        let outcome = backend.squash_change(dir.path(), &child_id).unwrap();
        assert_eq!(outcome.summary, format!("Squashed {child_id} into {base_id}"));
        assert_eq!(outcome.target_change.as_deref(), Some(base_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        // The parent now carries both descriptions and the combined content.
        let combined = node_by_description(&after, "feat: base work\n\nfix: tweak");
        assert_eq!(combined.id, base_id);
        let detail = backend.change_detail(dir.path(), &base_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt", "b.txt"]);
        // The squashed change is gone; the bookmark moved to the parent; the
        // working copy respawned as a new empty change on it.
        assert!(!after.nodes.iter().any(|n| n.id == child_id));
        let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
        assert_eq!(topic.target, base_id);
        assert_ne!(after.working_copy, child_id);
        let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
        assert_eq!(wc_node.parents, vec![base_id]);
        assert!(wc_node.is_empty);
        assert!(after.operations[0]
            .description
            .starts_with("squash commits into "));
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn restore_file_discards_one_files_changes() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
        let child_tree = file_tree(&store, &[("a.txt", "two\n"), ("b.txt", "bee\n")]);
        let child =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "fix: tweak", child_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up restore stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let child_id = before.working_copy.clone();

        let outcome = backend.restore_file(dir.path(), &child_id, "a.txt", None).unwrap();
        assert_eq!(
            outcome.summary,
            format!("Discarded changes to a.txt in {child_id}")
        );
        assert!(outcome.operation_id.is_some());

        // Only b.txt still differs from the parent; a.txt went back to the
        // parent's content.
        let detail = backend.change_detail(dir.path(), &child_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["b.txt"]);

        // Restoring an untouched file records nothing.
        let noop = backend.restore_file(dir.path(), &child_id, "a.txt", None).unwrap();
        assert!(noop.operation_id.is_none());
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn change_evolog_reports_the_predecessor_chain() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let feature_id = before
            .nodes
            .iter()
            .find(|n| n.description == "feat: first change")
            .unwrap()
            .id
            .clone();

        // A never-rewritten change answers just its current version, wearing
        // the operation that created it.
        let evolog = backend.change_evolog(dir.path(), &feature_id).unwrap();
        assert_eq!(evolog.id, feature_id);
        assert_eq!(evolog.entries.len(), 1);
        assert_eq!(evolog.entries[0].description, "feat: first change");
        assert_eq!(
            evolog.entries[0].op_description.as_deref(),
            Some("set up test stack")
        );
        assert!(!evolog.truncated);

        // Each rewrite stacks a version on top with its op metadata.
        backend.describe(dir.path(), &feature_id, "feat: better title").unwrap();
        let evolog = backend.change_evolog(dir.path(), &feature_id).unwrap();
        assert_eq!(evolog.entries.len(), 2);
        assert_eq!(evolog.entries[0].description, "feat: better title");
        assert!(evolog.entries[0]
            .op_description
            .as_deref()
            .unwrap()
            .starts_with("describe commit"));
        assert!(evolog.entries[0].op_id.is_some());
        assert!(!evolog.entries[0].op_timestamp.as_deref().unwrap().is_empty());
        assert_eq!(evolog.entries[1].description, "feat: first change");
        assert_ne!(evolog.entries[0].commit_id, evolog.entries[1].commit_id);

        // ("zzzzzzzz" would be the root change; pick a prefix that cannot
        // resolve in this repo instead.)
        let err = backend.change_evolog(dir.path(), "qponmlkz").unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)));
    }

    #[test]
    fn restore_change_version_round_trips_and_undoes() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let tree = file_tree(&store, &[("notes.txt", "hello\n")]);
        let feature = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: v1", tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &feature))
            .unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up evolog stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let change_id = before.working_copy.clone();
        let original_commit = before
            .nodes
            .iter()
            .find(|n| n.id == change_id)
            .unwrap()
            .commit_id
            .clone();

        // Two rewrites: a new description, then the file's diff discarded.
        backend.describe(dir.path(), &change_id, "feat: v2").unwrap();
        backend.restore_file(dir.path(), &change_id, "notes.txt", None).unwrap();
        let evolog = backend.change_evolog(dir.path(), &change_id).unwrap();
        assert_eq!(evolog.entries.len(), 3);
        assert!(backend.change_detail(dir.path(), &change_id).unwrap().files.is_empty());

        // Restore to the original version: tree and description both return.
        let outcome = backend
            .restore_change_version(dir.path(), &change_id, &original_commit)
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!("Restored {change_id} to version {original_commit}")
        );
        let op = outcome.operation_id.clone().unwrap();
        let after = backend.open(dir.path()).unwrap();
        let node = after.nodes.iter().find(|n| n.id == change_id).unwrap();
        assert_eq!(node.description, "feat: v1");
        let paths: Vec<String> = backend
            .change_detail(dir.path(), &change_id)
            .unwrap()
            .files
            .into_iter()
            .map(|f| f.path)
            .collect();
        assert_eq!(paths, vec!["notes.txt"]);
        assert!(after.operations[0].description.starts_with("restore commit"));
        let evolog = backend.change_evolog(dir.path(), &change_id).unwrap();
        assert_eq!(evolog.entries.len(), 4);
        assert_eq!(evolog.entries[0].description, "feat: v1");

        // Restoring to what the change already carries records nothing.
        let noop = backend
            .restore_change_version(dir.path(), &change_id, &original_commit)
            .unwrap();
        assert!(noop.operation_id.is_none());

        // The op log undoes it like any other mutation.
        backend.revert_operation(dir.path(), &op).unwrap();
        let reverted = backend.open(dir.path()).unwrap();
        let node = reverted.nodes.iter().find(|n| n.id == change_id).unwrap();
        assert_eq!(node.description, "feat: v2");
        assert!(backend.change_detail(dir.path(), &change_id).unwrap().files.is_empty());
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn restore_change_version_refuses_foreign_versions() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let feature_id = before
            .nodes
            .iter()
            .find(|n| n.description == "feat: first change")
            .unwrap()
            .id
            .clone();
        let trunk_node = before
            .nodes
            .iter()
            .find(|n| n.description == "release: cut 1.0")
            .unwrap()
            .clone();

        // Another change's commit is not a version of this one.
        let err = backend
            .restore_change_version(dir.path(), &feature_id, &trunk_node.commit_id)
            .unwrap_err();
        assert!(err.to_string().contains("not an earlier version"), "got {err}");

        // A commit id resolving to nothing refuses with the stale story.
        let err = backend
            .restore_change_version(dir.path(), &feature_id, "feedfacefeed")
            .unwrap_err();
        assert!(err.to_string().contains("no version"), "got {err}");

        // Immutable changes refuse before any version is looked up.
        let err = backend
            .restore_change_version(dir.path(), &trunk_node.id, &trunk_node.commit_id)
            .unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");

        // Nothing was recorded by any refusal.
        assert_eq!(
            backend.open(dir.path()).unwrap().operations[0].description,
            "set up test stack"
        );
    }

    #[test]
    fn file_annotate_attributes_lines_to_their_changes() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base = write_commit_with_tree(
            &mut tx,
            vec![root_commit_id],
            "feat: base lines",
            file_tree(&store, &[("src/notes.txt", b"alpha\nbeta\ngamma\n" as &[u8])]),
        );
        let edit = write_commit_with_tree(
            &mut tx,
            vec![base.id().clone()],
            "feat: rework beta\n\nwhy: beta needed work\n",
            file_tree(
                &store,
                &[
                    ("src/notes.txt", b"alpha\nbeta reworked\ngamma\ndelta\n" as &[u8]),
                    ("logo.bin", b"\x00\x01\x02" as &[u8]),
                ],
            ),
        );
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &edit)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up annotate stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();
        let base_node = node_by_description(&snapshot, "feat: base lines").clone();
        let edit_node = snapshot
            .nodes
            .iter()
            .find(|n| n.description.starts_with("feat: rework beta"))
            .unwrap()
            .clone();

        // At the edited change, each line wears the change that introduced
        // it; origins list in first-appearance order and summaries are the
        // description's first line.
        let annotation = backend
            .file_annotate(dir.path(), &edit_node.id, "src/notes.txt")
            .unwrap();
        assert_eq!(annotation.id, edit_node.id);
        assert_eq!(annotation.path, "src/notes.txt");
        assert!(!annotation.truncated);
        let texts: Vec<&str> = annotation.lines.iter().map(|l| l.text.as_str()).collect();
        assert_eq!(texts, vec!["alpha", "beta reworked", "gamma", "delta"]);
        let origins: Vec<u32> = annotation.lines.iter().map(|l| l.origin).collect();
        assert_eq!(origins, vec![0, 1, 0, 1]);
        assert_eq!(annotation.origins.len(), 2);
        assert_eq!(annotation.origins[0].id, base_node.id);
        assert_eq!(annotation.origins[0].change_id, base_node.id);
        assert_eq!(annotation.origins[0].commit_id, base_node.commit_id);
        assert_eq!(annotation.origins[0].summary, "feat: base lines");
        assert_eq!(annotation.origins[0].author, "Test User");
        assert!(!annotation.origins[0].timestamp.is_empty());
        assert_eq!(annotation.origins[1].id, edit_node.id);
        assert_eq!(annotation.origins[1].summary, "feat: rework beta");

        // At the base change the file is all its own.
        let annotation = backend
            .file_annotate(dir.path(), &base_node.id, "src/notes.txt")
            .unwrap();
        assert_eq!(annotation.lines.len(), 3);
        assert_eq!(annotation.origins.len(), 1);
        assert_eq!(annotation.origins[0].id, base_node.id);
        assert!(annotation.lines.iter().all(|l| l.origin == 0));

        // Refusals: a binary file, a path absent from the tree, an invalid
        // path, and an unknown change.
        let err = backend
            .file_annotate(dir.path(), &edit_node.id, "logo.bin")
            .unwrap_err();
        assert!(err.to_string().contains("binary"), "got {err}");
        let err = backend
            .file_annotate(dir.path(), &base_node.id, "logo.bin")
            .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "got {err}");
        // ".." is just an (absent) tree key — no traversal happens; an
        // absolute path fails jj-lib's validation outright.
        let err = backend
            .file_annotate(dir.path(), &edit_node.id, "../outside.txt")
            .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "got {err}");
        let err = backend
            .file_annotate(dir.path(), &edit_node.id, "/etc/passwd")
            .unwrap_err();
        assert!(err.to_string().contains("not a valid repository path"), "got {err}");
        let err = backend
            .file_annotate(dir.path(), "qponmlkz", "src/notes.txt")
            .unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)), "got {err:?}");
    }

    #[test]
    fn file_annotate_refuses_conflicted_files() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
        let err = backend
            .file_annotate(dir.path(), &theirs_id, "notes.txt")
            .unwrap_err();
        assert!(err.to_string().contains("conflicted"), "got {err}");
    }

    const BEFORE_RENAME: &str =
        "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";

    fn rename_with_edits(root: &Path, backend: &JjBackend) -> String {
        build_colocated_repo(root, backend);
        std::fs::write(root.join("file.txt"), BEFORE_RENAME).unwrap();
        let base = backend.refresh(root).unwrap().working_copy;
        backend.new_change(root, &base).unwrap();
        std::fs::rename(root.join("file.txt"), root.join("moved.txt")).unwrap();
        let edited = BEFORE_RENAME
            .replace("two\n", "two edited\n")
            .replace("eleven\n", "eleven edited\n");
        std::fs::write(root.join("moved.txt"), edited).unwrap();
        backend.refresh(root).unwrap().working_copy
    }

    #[test]
    fn discarding_a_rename_restores_the_original_path() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let wc = rename_with_edits(root, &backend);
        let diff = backend.change_diff(root, &wc).unwrap();
        assert_eq!(diff.files[0].status, FileStatus::Renamed);
        backend.restore_file(root, &wc, "moved.txt", None).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            BEFORE_RENAME
        );
        assert!(!root.join("moved.txt").exists());
        assert!(backend.change_detail(root, &wc).unwrap().files.is_empty());
    }

    #[test]
    fn splitting_a_rename_keeps_both_paths_together() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let wc = rename_with_edits(root, &backend);
        std::fs::write(root.join("other.txt"), "stay behind\n").unwrap();
        backend.refresh(root).unwrap();
        backend
            .split_change(
                root,
                &wc,
                &[SplitSelection::whole("moved.txt")],
                "move file",
            )
            .unwrap();
        let selected = backend.change_detail(root, &wc).unwrap();
        assert_eq!(selected.files.len(), 1);
        assert_eq!(selected.files[0].status, FileStatus::Renamed);
        assert_eq!(selected.files[0].renamed_from.as_deref(), Some("file.txt"));
        let remainder = backend.open(root).unwrap().working_copy;
        let rest = backend.change_detail(root, &remainder).unwrap();
        assert_eq!(rest.files.len(), 1);
        assert_eq!(rest.files[0].path, "other.txt");
    }

    #[test]
    fn hunk_selections_on_a_rename_use_the_original_contents() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let wc = rename_with_edits(root, &backend);
        let diff = backend.change_diff(root, &wc).unwrap();
        let hunks = text_hunks(&diff, "moved.txt");
        assert_eq!(hunks.len(), 2);
        let first = hunk_coords(&hunks[0]);
        let original_edit = std::fs::read(root.join("moved.txt")).unwrap();
        let discarded = backend
            .restore_file(root, &wc, "moved.txt", Some(std::slice::from_ref(&first)))
            .unwrap();
        assert!(!root.join("file.txt").exists());
        assert_eq!(
            std::fs::read_to_string(root.join("moved.txt")).unwrap(),
            BEFORE_RENAME.replace("eleven\n", "eleven edited\n")
        );
        backend
            .revert_operation(root, &discarded.operation_id.unwrap())
            .unwrap();
        backend
            .split_change(
                root,
                &wc,
                &[SplitSelection {
                    path: "moved.txt".into(),
                    hunks: Some(vec![first]),
                }],
                "move and edit",
            )
            .unwrap();
        let selected = backend.change_diff(root, &wc).unwrap();
        assert_eq!(selected.files.len(), 1);
        assert_eq!(selected.files[0].status, FileStatus::Renamed);
        assert_eq!(
            line_texts(&text_hunks(&selected, "moved.txt")[0], DiffLineKind::Added),
            ["two edited"]
        );
        let remainder = backend.open(root).unwrap().working_copy;
        let diff = backend.change_diff(root, &remainder).unwrap();
        assert_eq!(diff.files.len(), 1);
        assert_eq!(diff.files[0].status, FileStatus::Modified);
        assert_eq!(
            line_texts(&text_hunks(&diff, "moved.txt")[0], DiffLineKind::Added),
            ["eleven edited"]
        );
        assert_eq!(
            std::fs::read(root.join("moved.txt")).unwrap(),
            original_edit
        );
    }

    #[test]
    fn discarding_a_copy_preserves_independent_edits_to_its_source() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let wc = rename_with_edits(root, &backend);
        let independent = BEFORE_RENAME.replace("three\n", "independent edit\n");
        std::fs::write(root.join("file.txt"), &independent).unwrap();
        backend.refresh(root).unwrap();
        let diff = backend.change_diff(root, &wc).unwrap();
        let copy = diff.files.iter().find(|f| f.path == "moved.txt").unwrap();
        assert_eq!(copy.status, FileStatus::Copied);
        backend.restore_file(root, &wc, "moved.txt", None).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            independent
        );
        assert!(!root.join("moved.txt").exists());
    }

    #[test]
    fn discarding_a_rename_preserves_files_created_under_its_old_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let wc = rename_with_edits(root, &backend);
        std::fs::create_dir(root.join("file.txt")).unwrap();
        std::fs::write(root.join("file.txt/keep"), "independent\n").unwrap();
        let before = backend.refresh(root).unwrap();
        let diff = backend.change_diff(root, &wc).unwrap();
        let moved = diff.files.iter().find(|f| f.path == "moved.txt").unwrap();
        assert_eq!(moved.status, FileStatus::Renamed);
        let error = backend
            .restore_file(root, &wc, "moved.txt", None)
            .unwrap_err();
        assert!(error.to_string().contains("file.txt/keep"), "{error}");
        assert_eq!(
            backend.open(root).unwrap().operations[0].id,
            before.operations[0].id
        );
        assert_eq!(
            std::fs::read_to_string(root.join("file.txt/keep")).unwrap(),
            "independent\n"
        );
    }

    #[test]
    fn a_file_moved_inside_its_old_name_can_still_be_restored() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let wc = rename_with_edits(root, &backend);
        std::fs::create_dir(root.join("file.txt")).unwrap();
        std::fs::rename(root.join("moved.txt"), root.join("file.txt/inside")).unwrap();
        backend.refresh(root).unwrap();
        backend
            .restore_file(root, &wc, "file.txt/inside", None)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join("file.txt")).unwrap(),
            BEFORE_RENAME
        );
        assert!(backend.change_detail(root, &wc).unwrap().files.is_empty());
    }

    #[test]
    fn restore_hunks_discards_only_the_selected_hunks() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // Two edits far enough apart for two hunks at 3 context lines.
        let old_notes = "n1\nn2\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n";
        let new_notes =
            "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\neleventh changed\nn12\n";
        let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
        let child_tree = file_tree(&store, &[("notes.txt", new_notes)]);
        let child =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "two edits", child_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up hunk restore")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let child_id = before.working_copy.clone();
        let diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let hunks = text_hunks(&diff, "notes.txt").to_vec();
        assert_eq!(hunks.len(), 2);

        // Refusals record nothing: stale coordinates (the change moved
        // under the surface), an empty hunk list, and a file the change
        // never touches.
        let stale = || SplitHunk {
            old_start: 999,
            new_start: 999,
            old_lines: 1,
            new_lines: 1,
            lines: None,
        };
        let err = backend
            .restore_file(dir.path(), &child_id, "notes.txt", Some(&[stale()]))
            .unwrap_err();
        assert!(err.to_string().contains("no longer matches"), "got {err}");
        let err = backend
            .restore_file(dir.path(), &child_id, "notes.txt", Some(&[]))
            .unwrap_err();
        assert!(err.to_string().contains("no hunks selected"), "got {err}");
        let err = backend
            .restore_file(dir.path(), &child_id, "elsewhere.txt", Some(&[stale()]))
            .unwrap_err();
        assert!(err.to_string().contains("no longer matches"), "got {err}");
        assert_eq!(
            backend.open(dir.path()).unwrap().operations[0].description,
            "set up hunk restore"
        );

        // Discard only the second edit: the first stays, and the working
        // copy file on disk (this is @) loses just that hunk.
        let outcome = backend
            .restore_file(dir.path(), &child_id, "notes.txt", Some(&[hunk_coords(&hunks[1])]))
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!("Discarded 1 hunk of notes.txt in {child_id}")
        );
        assert!(outcome.operation_id.is_some());
        let after = backend.open(dir.path()).unwrap();
        assert!(after.operations[0]
            .description
            .starts_with("restore 1 hunk of notes.txt in commit "));
        let after_diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let after_hunks = text_hunks(&after_diff, "notes.txt");
        assert_eq!(after_hunks.len(), 1);
        assert_eq!(
            line_texts(&after_hunks[0], DiffLineKind::Added),
            vec!["second changed"]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n"
        );

        // Selecting every remaining hunk is the whole-file restore: the
        // file drops out of the change and the phrasing says so.
        let remaining = text_hunks(&after_diff, "notes.txt").to_vec();
        let coords: Vec<SplitHunk> = remaining.iter().map(hunk_coords).collect();
        let outcome = backend
            .restore_file(dir.path(), &child_id, "notes.txt", Some(&coords))
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!("Discarded changes to notes.txt in {child_id}")
        );
        let detail = backend.change_detail(dir.path(), &child_id).unwrap();
        assert!(detail.files.is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            old_notes
        );
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn duplicate_copies_a_change_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("topic"),
            RefTarget::normal(base.id().clone()),
        );
        let wc = write_commit(&mut tx, vec![base.id().clone()], "");
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up duplicate stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let original_id = node_by_description(&before, "feat: base work").id.clone();

        let outcome = backend.duplicate_change(dir.path(), &original_id).unwrap();
        let copy_id = outcome.target_change.clone().expect("copy id");
        assert_ne!(copy_id, original_id);
        assert_eq!(
            outcome.summary,
            format!("Duplicated {original_id} as {copy_id}")
        );

        // Both changes exist with the same description and parents; the
        // bookmark stays on the original.
        let after = backend.open(dir.path()).unwrap();
        let original = after.nodes.iter().find(|n| n.id == original_id).unwrap();
        let copy = after.nodes.iter().find(|n| n.id == copy_id).unwrap();
        assert_eq!(copy.description, original.description);
        assert_eq!(copy.parents, original.parents);
        assert!(copy.bookmarks.is_empty());
        assert!(original.bookmarks.contains(&"topic".to_owned()));

        // The op log undoes a duplicate: an operation that only adds a
        // head must not read as "already undone" (the merge records the
        // added head as an abandoned commit, not a view edit).
        let undone = backend
            .revert_operation(dir.path(), &outcome.operation_id.unwrap())
            .unwrap();
        assert!(undone.operation_id.is_some());
        let restored = backend.open(dir.path()).unwrap();
        assert!(!restored.nodes.iter().any(|n| n.id == copy_id));
        // No freshness assert: duplicating moves no working copy, so —
        // like a bookmark op — the recorded wc operation legitimately
        // stays one op behind (same tree ⇒ fresh at runtime).
    }

    #[test]
    fn revert_creates_a_back_out_change_on_the_working_copy() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
        let target_tree = file_tree(&store, &[("a.txt", "one\ntwo\n")]);
        let target =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "feat: add two", target_tree);
        // A clean `jj new` on the target: the working copy carries the
        // target's tree, so the reverse diff applies without conflict.
        let wc_tree = file_tree(&store, &[("a.txt", "one\ntwo\n")]);
        let wc = write_commit_with_tree(&mut tx, vec![target.id().clone()], "", wc_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up revert stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let target_id = node_by_description(&before, "feat: add two").id.clone();

        let outcome = backend.revert_change(dir.path(), &target_id).unwrap();
        let new_id = outcome.target_change.clone().expect("back-out id");
        assert_ne!(new_id, target_id);
        assert_eq!(outcome.summary, format!("Reverted {target_id} as {new_id}"));

        // The back-out sits on `@` (which did not move), described like the
        // CLI's revert template, and its diff undoes exactly the target's.
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.working_copy, wc_id);
        let back_out = after.nodes.iter().find(|n| n.id == new_id).unwrap();
        assert_eq!(back_out.parents, vec![wc_id.clone()]);
        assert!(
            back_out.description.starts_with("Revert \"feat: add two\""),
            "got {}",
            back_out.description
        );
        assert!(back_out.description.contains("This reverts commit "));
        assert!(!back_out.has_conflict);
        let detail = backend.change_detail(dir.path(), &new_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt"]);

        // The op log undoes it: reverting the recorded operation removes
        // the back-out again.
        let undone = backend
            .revert_operation(dir.path(), &outcome.operation_id.unwrap())
            .unwrap();
        assert!(undone.operation_id.is_some());
        let restored = backend.open(dir.path()).unwrap();
        assert!(!restored.nodes.iter().any(|n| n.id == new_id));
        // No freshness assert: like duplicate, the working copy never moves,
        // so the recorded wc operation legitimately stays behind.
    }

    #[test]
    fn revert_backs_out_what_a_merge_itself_introduced() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
        let left_tree = file_tree(&store, &[("a.txt", "one\n"), ("left.txt", "l\n")]);
        let left = write_commit_with_tree(&mut tx, vec![base.id().clone()], "feat: left", left_tree);
        let right_tree = file_tree(&store, &[("a.txt", "one\n"), ("right.txt", "r\n")]);
        let right =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "feat: right", right_tree);
        // The merge carries extra.txt beyond what its parents auto-merge
        // to, so reverting the merge must back out exactly that.
        let merge_tree = file_tree(
            &store,
            &[
                ("a.txt", "one\n"),
                ("left.txt", "l\n"),
                ("right.txt", "r\n"),
                ("extra.txt", "x\n"),
            ],
        );
        let merge = write_commit_with_tree(
            &mut tx,
            vec![left.id().clone(), right.id().clone()],
            "merge: join sides",
            merge_tree.clone(),
        );
        let wc = write_commit_with_tree(&mut tx, vec![merge.id().clone()], "", merge_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up merge revert stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let merge_id = node_by_description(&before, "merge: join sides").id.clone();

        let outcome = backend.revert_change(dir.path(), &merge_id).unwrap();
        let new_id = outcome.target_change.clone().expect("back-out id");

        // Only the merge's own contribution is backed out; what its
        // parents brought in stays.
        let back_out_detail = backend.change_detail(dir.path(), &new_id).unwrap();
        let paths: Vec<&str> = back_out_detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["extra.txt"]);
        let after = backend.open(dir.path()).unwrap();
        let back_out = after.nodes.iter().find(|n| n.id == new_id).unwrap();
        assert!(
            back_out.description.starts_with("Revert \"merge: join sides\""),
            "got {}",
            back_out.description
        );
        assert!(!back_out.has_conflict);
    }

    #[test]
    fn absorb_sinks_edits_into_the_ancestor_that_owns_the_lines() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // The base introduces every line, so an edit to line two annotates
        // back to it; the working copy carries that edit.
        let base_tree = file_tree(&store, &[("a.txt", "one\ntwo\nthree\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
        let wc_tree = file_tree(&store, &[("a.txt", "one\nTWO\nthree\n")]);
        assert_eq!(
            absorb_lines(&base.tree(), &wc_tree, "a.txt").as_deref(),
            Some(" (L2)")
        );
        let wc = write_commit_with_tree(&mut tx, vec![base.id().clone()], "", wc_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up absorb stack")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let base_id = node_by_description(&before, "feat: base work").id.clone();

        let op = &before.operations[0].id;
        let plan = backend.preview_absorb(dir.path(), &wc_id, op).unwrap();
        assert_eq!(plan.targets.len(), 1);
        assert_eq!(plan.targets[0].id, base_id);
        assert_eq!(plan.targets[0].file_labels, ["a.txt"]);
        assert!(plan.remaining.is_empty());
        assert_eq!(
            backend.open(dir.path()).unwrap().operations,
            before.operations
        );
        let outcome = backend
            .absorb_at_operation(dir.path(), &wc_id, Some(&plan))
            .unwrap();
        assert!(outcome.summary.contains("Absorbed changes"));
        assert!(outcome.operation_id.is_some());

        // The edit lives in the base now; the fully-absorbed working copy
        // was discarded and respawned empty.
        let after = backend.open(dir.path()).unwrap();
        let detail = backend.change_detail(dir.path(), &base_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt"]);
        let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
        assert!(wc_node.is_empty);
        backend.undo(dir.path()).unwrap();
        std::fs::write(dir.path().join("new"), "unclaimed").unwrap();
        assert!(backend
            .absorb_at_operation(dir.path(), &wc_id, Some(&plan))
            .is_err());
        let refreshed = backend.open(dir.path()).unwrap();
        let partial = backend
            .preview_absorb(dir.path(), &wc_id, &refreshed.operations[0].id)
            .unwrap();
        assert_eq!(partial.remaining, ["new"]);
        backend
            .absorb_at_operation(dir.path(), &wc_id, Some(&partial))
            .unwrap();
        let remaining = backend.change_detail(dir.path(), &wc_id).unwrap().files;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, "new");
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn absorb_refuses_when_no_mutable_ancestor_claims_the_lines() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        write_repo_config(
            dir.path(),
            "revset-aliases.\"immutable_heads()\" = \"main\"\n",
        );
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();
        // The side experiment sits directly on the root: no mutable
        // ancestor exists to absorb into.
        let side = node_by_description(&snapshot, "wip: side experiment").id.clone();
        let err = backend.absorb_change(dir.path(), &side).unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)));
    }

    #[test]
    fn squash_refuses_immutable_parents_and_merges() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();

        // "feat: first change" sits directly on trunk, which is immutable.
        let feature_id = node_by_description(&snapshot, "feat: first change").id.clone();
        let err = backend.squash_change(dir.path(), &feature_id).unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)));

        // Merge commits refuse: squashing into multiple parents is ambiguous.
        let merge_dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, merge_dir.path(), DEFAULT))
                .unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let mut tx = repo.start_transaction();
        let a = write_commit(&mut tx, vec![root_commit_id.clone()], "side a");
        let b = write_commit(&mut tx, vec![root_commit_id], "side b");
        let merge = write_commit(&mut tx, vec![a.id().clone(), b.id().clone()], "merge");
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &merge)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up merge")).unwrap();

        let backend = test_backend();
        let snapshot = backend.open(merge_dir.path()).unwrap();
        let merge_id = node_by_description(&snapshot, "merge").id.clone();
        let err = backend.squash_change(merge_dir.path(), &merge_id).unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");

        // Nothing was recorded in either repo.
        let after = backend.open(merge_dir.path()).unwrap();
        assert_eq!(after.operations[0].description, "set up merge");
    }

    #[test]
    fn split_working_copy_carves_selected_files_off_the_bottom() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
        let mixed_tree = file_tree(
            &store,
            &[("a.txt", "two\n"), ("b.txt", "bee\n"), ("c.txt", "sea\n")],
        );
        let mixed =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed work", mixed_tree);
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("topic"),
            RefTarget::normal(mixed.id().clone()),
        );
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up split fixture")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let mixed_id = before.working_copy.clone();
        let base_id = node_by_description(&before, "feat: base").id.clone();

        let outcome = backend
            .split_change(
                dir.path(),
                &mixed_id,
                &[
                    SplitSelection::whole("a.txt"),
                    SplitSelection::whole("c.txt"),
                ],
                "refactor: carve a and c",
            )
            .unwrap();
        // Selection stays on the carved half, which keeps the change id.
        assert_eq!(outcome.target_change.as_deref(), Some(mixed_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        // The carved half: same change id, the new description, only the
        // selected files, sitting on the original parent.
        let carved = after.nodes.iter().find(|n| n.id == mixed_id).unwrap();
        assert_eq!(carved.description, "refactor: carve a and c");
        assert_eq!(carved.parents, vec![base_id]);
        assert_eq!(carved.kind, NodeKind::Mutable);
        let carved_files = backend.change_detail(dir.path(), &mixed_id).unwrap();
        let paths: Vec<&str> = carved_files.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["a.txt", "c.txt"]);

        // The remainder: a new change directly on top with the original
        // description, the unselected file, the bookmark, and the working
        // copy — jj's split rule.
        let remainder = node_by_description(&after, "mixed work");
        assert_ne!(remainder.id, mixed_id);
        assert_eq!(remainder.parents, vec![mixed_id.clone()]);
        assert_eq!(remainder.kind, NodeKind::WorkingCopy);
        assert_eq!(after.working_copy, remainder.id);
        assert!(remainder.bookmarks.contains(&"topic".to_owned()));
        let remainder_files = backend.change_detail(dir.path(), &remainder.id).unwrap();
        let paths: Vec<&str> = remainder_files.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["b.txt"]);

        assert_eq!(
            outcome.summary,
            format!("Split {mixed_id}: kept 2 files, the rest moved to {}", remainder.id)
        );
        assert!(after.operations[0].description.starts_with("split commit "));
        // Splitting @ leaves the same files on disk (the remainder's tree is
        // the original tree), recorded fresh at the new operation.
        assert!(dir.path().join("a.txt").exists());
        assert!(dir.path().join("b.txt").exists());
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn split_mid_stack_rebases_descendants_onto_the_remainder() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let middle_tree = file_tree(&store, &[("a.txt", "aaa\n"), ("b.txt", "bbb\n")]);
        let middle =
            write_commit_with_tree(&mut tx, vec![root_commit_id], "mixed middle", middle_tree);
        let child_tree = file_tree(
            &store,
            &[("a.txt", "aaa\n"), ("b.txt", "bbb\n"), ("d.txt", "ddd\n")],
        );
        let child =
            write_commit_with_tree(&mut tx, vec![middle.id().clone()], "child work", child_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up mid-stack split")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let middle_id = node_by_description(&before, "mixed middle").id.clone();
        let child_id = before.working_copy.clone();

        let outcome = backend
            .split_change(dir.path(), &middle_id, &[SplitSelection::whole("b.txt")], "fix: only b")
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!(
                "Split {middle_id}: kept 1 file, the rest moved to {}",
                node_by_description(&backend.open(dir.path()).unwrap(), "mixed middle").id
            )
        );

        let after = backend.open(dir.path()).unwrap();
        let carved = after.nodes.iter().find(|n| n.id == middle_id).unwrap();
        assert_eq!(carved.description, "fix: only b");
        let remainder = node_by_description(&after, "mixed middle");
        assert_eq!(remainder.parents, vec![middle_id.clone()]);
        // The descendant rebased onto the remainder, and the working copy
        // followed it; its content is untouched.
        let child_node = after.nodes.iter().find(|n| n.id == child_id).unwrap();
        assert_eq!(child_node.parents, vec![remainder.id.clone()]);
        assert_eq!(after.working_copy, child_id);
        let child_files = backend.change_detail(dir.path(), &child_id).unwrap();
        let paths: Vec<&str> = child_files.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["d.txt"]);
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn split_refusals_record_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();
        let tree = file_tree(&store, &[("a.txt", "aaa\n"), ("b.txt", "bbb\n")]);
        let mixed = write_commit_with_tree(&mut tx, vec![root_commit_id], "mixed", tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up split refusals")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();
        let mixed_id = snapshot.working_copy.clone();

        // A selection that changes nothing (unknown path, or no paths at
        // all) and one that covers every change are both refused — the
        // curated deviation from the CLI's warn-and-proceed.
        let err = backend
            .split_change(dir.path(), &mixed_id, &[SplitSelection::whole("zz.txt")], "x")
            .unwrap_err();
        assert!(
            err.to_string().contains("none of the selected files"),
            "got {err}"
        );
        let err = backend.split_change(dir.path(), &mixed_id, &[], "x").unwrap_err();
        assert!(
            err.to_string().contains("none of the selected files"),
            "got {err}"
        );
        let err = backend
            .split_change(
                dir.path(),
                &mixed_id,
                &[
                    SplitSelection::whole("a.txt"),
                    SplitSelection::whole("b.txt"),
                ],
                "x",
            )
            .unwrap_err();
        assert!(err.to_string().contains("covers every change"), "got {err}");

        // Immutable targets refuse like every mutation.
        let root_id = snapshot
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Immutable)
            .unwrap()
            .id
            .clone();
        let err = backend
            .split_change(dir.path(), &root_id, &[SplitSelection::whole("a.txt")], "x")
            .unwrap_err();
        assert!(matches!(
            err,
            BackendError::ImmutableChange(_) | BackendError::MutationFailed(_)
        ));

        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations[0].description, "set up split refusals");
    }

    /// Build the coordinates the split panel would send for a rendered
    /// hunk — the same derivation the UI uses.
    fn hunk_coords(hunk: &DiffHunk) -> SplitHunk {
        SplitHunk {
            old_start: hunk.old_start,
            new_start: hunk.new_start,
            old_lines: hunk.lines.iter().filter(|l| l.kind != DiffLineKind::Added).count() as u32,
            new_lines: hunk.lines.iter().filter(|l| l.kind != DiffLineKind::Removed).count()
                as u32,
            lines: None,
        }
    }

    /// The same coordinates narrowed to a line pick — what the split
    /// panel's per-line checkboxes would send.
    fn hunk_lines(hunk: &DiffHunk, picks: &[u32]) -> SplitHunk {
        SplitHunk {
            lines: Some(picks.to_vec()),
            ..hunk_coords(hunk)
        }
    }

    fn text_hunks<'a>(diff: &'a ChangeDiff, path: &str) -> &'a [DiffHunk] {
        let file = diff.files.iter().find(|f| f.path == path).unwrap();
        match &file.content {
            FileDiffContent::Text { hunks, .. } => hunks,
            other => panic!("expected text content for {path}, got {other:?}"),
        }
    }

    fn line_texts(hunk: &DiffHunk, kind: DiffLineKind) -> Vec<String> {
        hunk.lines
            .iter()
            .filter(|l| l.kind == kind)
            .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
            .collect()
    }

    #[test]
    fn split_by_hunks_carves_selected_hunks_of_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // Two edits far enough apart for two hunks at 3 context lines,
        // plus a whole extra file and a binary file that stays behind.
        let old_src = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\nl12\n";
        let new_src = "l1\ntwo changed\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\neleven changed\nl12\n";
        let base_tree = file_tree(
            &store,
            &[("src.txt", old_src.as_bytes()), ("bin.dat", b"\x00one".as_slice())],
        );
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
        let mixed_tree = file_tree(
            &store,
            &[
                ("src.txt", new_src.as_bytes()),
                ("bin.dat", b"\x00two".as_slice()),
                ("other.txt", b"whole\n".as_slice()),
            ],
        );
        let mixed =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed work", mixed_tree);
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("topic"),
            RefTarget::normal(mixed.id().clone()),
        );
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up hunk split fixture")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let mixed_id = before.working_copy.clone();
        let diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
        let hunks = text_hunks(&diff, "src.txt");
        assert_eq!(hunks.len(), 2, "fixture edits should render as two hunks");
        let src = diff.files.iter().find(|f| f.path == "src.txt").unwrap();
        let FileDiffContent::Text { gaps, .. } = &src.content else {
            unreachable!()
        };
        assert_eq!(gaps, &["", "l6\nl7\n", ""]);

        // Hunk selection on a binary file refuses before anything runs.
        let err = backend
            .split_change(
                dir.path(),
                &mixed_id,
                &[SplitSelection {
                    path: "bin.dat".to_owned(),
                    hunks: Some(vec![hunk_coords(&hunks[0])]),
                }],
                "x",
            )
            .unwrap_err();
        assert!(err.to_string().contains("binary"), "got {err}");
        assert_eq!(
            backend.open(dir.path()).unwrap().operations[0].description,
            "set up hunk split fixture"
        );

        // Carve the whole extra file plus only the first hunk of src.txt.
        let outcome = backend
            .split_change(
                dir.path(),
                &mixed_id,
                &[
                    SplitSelection::whole("other.txt"),
                    SplitSelection {
                        path: "src.txt".to_owned(),
                        hunks: Some(vec![hunk_coords(&hunks[0])]),
                    },
                ],
                "carve: other plus the first hunk",
            )
            .unwrap();
        assert_eq!(outcome.target_change.as_deref(), Some(mixed_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        let remainder = node_by_description(&after, "mixed work");
        assert_eq!(
            outcome.summary,
            format!(
                "Split {mixed_id}: kept 1 file and parts of 1 more, the rest moved to {}",
                remainder.id
            )
        );

        // The carved half: the whole file plus src.txt with only the first
        // edit applied over the parent content.
        let carved = after.nodes.iter().find(|n| n.id == mixed_id).unwrap();
        assert_eq!(carved.description, "carve: other plus the first hunk");
        let carved_detail = backend.change_detail(dir.path(), &mixed_id).unwrap();
        let paths: Vec<&str> = carved_detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["other.txt", "src.txt"]);
        let carved_diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
        let carved_hunks = text_hunks(&carved_diff, "src.txt");
        assert_eq!(carved_hunks.len(), 1);
        assert_eq!(line_texts(&carved_hunks[0], DiffLineKind::Removed), vec!["l2"]);
        assert_eq!(line_texts(&carved_hunks[0], DiffLineKind::Added), vec!["two changed"]);

        // The remainder: the second edit and the binary change, on top of
        // the carved half, with the bookmark and working copy following.
        assert_eq!(remainder.parents, vec![mixed_id.clone()]);
        assert_eq!(after.working_copy, remainder.id);
        let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
        assert_eq!(topic.target, remainder.id);
        let rem_detail = backend.change_detail(dir.path(), &remainder.id).unwrap();
        let rem_paths: Vec<&str> = rem_detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(rem_paths, vec!["bin.dat", "src.txt"]);
        let rem_diff = backend.change_diff(dir.path(), &remainder.id).unwrap();
        let rem_hunks = text_hunks(&rem_diff, "src.txt");
        assert_eq!(rem_hunks.len(), 1);
        assert_eq!(line_texts(&rem_hunks[0], DiffLineKind::Removed), vec!["l11"]);
        assert_eq!(line_texts(&rem_hunks[0], DiffLineKind::Added), vec!["eleven changed"]);

        // Nothing moved on disk: the working copy still holds every edit.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("src.txt")).unwrap(),
            new_src
        );
        assert!(after.operations[0].description.starts_with("split commit "));
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn split_single_file_change_by_hunks() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let old_notes = "n1\nn2\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n";
        let new_notes = "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\neleventh changed\nn12\n";
        let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
        let child_tree = file_tree(&store, &[("notes.txt", new_notes)]);
        let child =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "two edits", child_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up single-file hunk split")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let child_id = before.working_copy.clone();
        let diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let hunks = text_hunks(&diff, "notes.txt");
        assert_eq!(hunks.len(), 2);

        // Refusals record nothing: stale coordinates (the change moved
        // under the panel), an empty hunk list, and a selection of every
        // hunk of the only changed file (nothing left to split off).
        let err = backend
            .split_change(
                dir.path(),
                &child_id,
                &[SplitSelection {
                    path: "notes.txt".to_owned(),
                    hunks: Some(vec![SplitHunk {
                        old_start: 999,
                        new_start: 999,
                        old_lines: 1,
                        new_lines: 1,
                        lines: None,
                    }]),
                }],
                "x",
            )
            .unwrap_err();
        assert!(err.to_string().contains("no longer matches"), "got {err}");
        let err = backend
            .split_change(
                dir.path(),
                &child_id,
                &[SplitSelection {
                    path: "notes.txt".to_owned(),
                    hunks: Some(Vec::new()),
                }],
                "x",
            )
            .unwrap_err();
        assert!(err.to_string().contains("no hunks selected"), "got {err}");
        let err = backend
            .split_change(
                dir.path(),
                &child_id,
                &[SplitSelection {
                    path: "notes.txt".to_owned(),
                    hunks: Some(hunks.iter().map(hunk_coords).collect()),
                }],
                "x",
            )
            .unwrap_err();
        assert!(err.to_string().contains("covers every change"), "got {err}");
        assert_eq!(
            backend.open(dir.path()).unwrap().operations[0].description,
            "set up single-file hunk split"
        );

        // A one-file change is still splittable at hunk granularity —
        // the case file-level selection could never serve.
        let outcome = backend
            .split_change(
                dir.path(),
                &child_id,
                &[SplitSelection {
                    path: "notes.txt".to_owned(),
                    hunks: Some(vec![hunk_coords(&hunks[1])]),
                }],
                "carve: the second edit",
            )
            .unwrap();
        let after = backend.open(dir.path()).unwrap();
        let remainder = node_by_description(&after, "two edits");
        assert_eq!(
            outcome.summary,
            format!(
                "Split {child_id}: kept parts of 1 file, the rest moved to {}",
                remainder.id
            )
        );
        let carved_diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let carved_hunks = text_hunks(&carved_diff, "notes.txt");
        assert_eq!(carved_hunks.len(), 1);
        assert_eq!(
            line_texts(&carved_hunks[0], DiffLineKind::Added),
            vec!["eleventh changed"]
        );
        let rem_diff = backend.change_diff(dir.path(), &remainder.id).unwrap();
        let rem_hunks = text_hunks(&rem_diff, "notes.txt");
        assert_eq!(rem_hunks.len(), 1);
        assert_eq!(
            line_texts(&rem_hunks[0], DiffLineKind::Added),
            vec!["second changed"]
        );
        assert_eq!(after.working_copy, remainder.id);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            new_notes
        );
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn split_by_lines_carves_single_lines_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // Two edits close enough to share one hunk at 3 context lines —
        // the case hunk granularity can never separate.
        let old_notes = "m1\nm2\nm3\nm4\nm5\nm6\nm7\nm8\n";
        let new_notes = "m1\ntwo changed\nm3\nfour changed\nm5\nm6\nm7\nm8\n";
        let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
        let child_tree = file_tree(&store, &[("notes.txt", new_notes)]);
        let child =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "two close edits", child_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up line split")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let child_id = before.working_copy.clone();
        let diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let hunks = text_hunks(&diff, "notes.txt").to_vec();
        assert_eq!(hunks.len(), 1, "both edits should share one hunk");
        let hunk = &hunks[0];
        let index_of = |kind: DiffLineKind, text: &str| {
            hunk.lines
                .iter()
                .position(|l| {
                    l.kind == kind
                        && l.segments.iter().map(|s| s.text.as_str()).collect::<String>() == text
                })
                .unwrap() as u32
        };
        let added_two = index_of(DiffLineKind::Added, "two changed");
        let context_m1 = index_of(DiffLineKind::Context, "m1");
        let all_changed: Vec<u32> = hunk
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| l.kind != DiffLineKind::Context)
            .map(|(i, _)| i as u32)
            .collect();

        // Refusals record nothing: a context-line pick, an out-of-range
        // pick (the change moved), an empty pick list, and picks that
        // cover every changed line of the only hunk (nothing left for
        // the remainder).
        let refusal = |picks: &[u32]| {
            backend
                .split_change(
                    dir.path(),
                    &child_id,
                    &[SplitSelection {
                        path: "notes.txt".to_owned(),
                        hunks: Some(vec![hunk_lines(hunk, picks)]),
                    }],
                    "x",
                )
                .unwrap_err()
                .to_string()
        };
        assert!(refusal(&[context_m1]).contains("context line"), "{}", refusal(&[context_m1]));
        assert!(refusal(&[99]).contains("no longer matches"), "{}", refusal(&[99]));
        assert!(refusal(&[]).contains("no lines selected"), "{}", refusal(&[]));
        assert!(
            refusal(&all_changed).contains("covers every change"),
            "{}",
            refusal(&all_changed)
        );
        assert_eq!(
            backend.open(dir.path()).unwrap().operations[0].description,
            "set up line split"
        );

        // Carve a single added line out — its removed partner and the
        // whole second edit stay behind.
        let outcome = backend
            .split_change(
                dir.path(),
                &child_id,
                &[SplitSelection {
                    path: "notes.txt".to_owned(),
                    hunks: Some(vec![hunk_lines(hunk, &[added_two])]),
                }],
                "carve: one added line",
            )
            .unwrap();
        assert_eq!(outcome.target_change.as_deref(), Some(child_id.as_str()));
        let carved_diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let carved_hunks = text_hunks(&carved_diff, "notes.txt");
        assert_eq!(carved_hunks.len(), 1);
        assert_eq!(
            line_texts(&carved_hunks[0], DiffLineKind::Added),
            vec!["two changed"]
        );
        assert_eq!(line_texts(&carved_hunks[0], DiffLineKind::Removed), Vec::<String>::new());

        let after = backend.open(dir.path()).unwrap();
        let remainder = node_by_description(&after, "two close edits");
        let rem_diff = backend.change_diff(dir.path(), &remainder.id).unwrap();
        let rem_hunks = text_hunks(&rem_diff, "notes.txt");
        assert_eq!(
            line_texts(&rem_hunks[0], DiffLineKind::Removed),
            vec!["m2", "m4"]
        );
        assert_eq!(
            line_texts(&rem_hunks[0], DiffLineKind::Added),
            vec!["four changed"]
        );

        // Round trip: squashing the remainder back reunites the change —
        // the original two edits, byte-identical file on disk.
        backend
            .squash_into(
                dir.path(),
                &remainder.id,
                &[SplitSelection::whole("notes.txt")],
                &child_id,
            )
            .unwrap();
        let merged_diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let merged_hunks = text_hunks(&merged_diff, "notes.txt");
        assert_eq!(merged_hunks.len(), 1);
        assert_eq!(
            line_texts(&merged_hunks[0], DiffLineKind::Removed),
            vec!["m2", "m4"]
        );
        assert_eq!(
            line_texts(&merged_hunks[0], DiffLineKind::Added),
            vec!["two changed", "four changed"]
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            new_notes
        );
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn squash_into_moves_selection_down_into_an_ancestor() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let old_notes = "n1\nn2\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n";
        let new_notes = "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\neleventh changed\nn12\n";
        let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
        let mixed_tree = file_tree(
            &store,
            &[("notes.txt", new_notes), ("b.txt", "bee\n"), ("c.txt", "sea\n")],
        );
        let mixed =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed work", mixed_tree);
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("topic"),
            RefTarget::normal(mixed.id().clone()),
        );
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up squash-into fixture")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let mixed_id = before.working_copy.clone();
        let base_id = node_by_description(&before, "feat: base").id.clone();
        let diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
        let hunks = text_hunks(&diff, "notes.txt");
        assert_eq!(hunks.len(), 2);

        // Move b.txt whole and only the first notes.txt hunk from the
        // working copy down into its ancestor.
        let outcome = backend
            .squash_into(
                dir.path(),
                &mixed_id,
                &[
                    SplitSelection::whole("b.txt"),
                    SplitSelection {
                        path: "notes.txt".to_owned(),
                        hunks: Some(vec![hunk_coords(&hunks[0])]),
                    },
                ],
                &base_id,
            )
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!("Moved 1 file and parts of 1 more from {mixed_id} into {base_id}")
        );
        // A partial move keeps the selection on the source, where the next
        // piece gets peeled off.
        assert_eq!(outcome.target_change.as_deref(), Some(mixed_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        assert!(after.operations[0].description.starts_with("squash commits into "));
        // Both descriptions and the bookmark stay put on a partial move.
        assert_eq!(node_by_description(&after, "feat: base").id, base_id);
        assert_eq!(node_by_description(&after, "mixed work").id, mixed_id);
        let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
        assert_eq!(topic.target, mixed_id);

        // The destination gained the file and the chosen hunk's edit.
        let detail = backend.change_detail(dir.path(), &base_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["b.txt", "notes.txt"]);
        let base_diff = backend.change_diff(dir.path(), &base_id).unwrap();
        let base_added: Vec<String> = text_hunks(&base_diff, "notes.txt")
            .iter()
            .flat_map(|h| line_texts(h, DiffLineKind::Added))
            .collect();
        assert!(base_added.contains(&"second changed".to_owned()));
        assert!(!base_added.contains(&"eleventh changed".to_owned()));

        // The source keeps the rest; the working copy stayed on it and the
        // files on disk are untouched — the moved content still sits below.
        let detail = backend.change_detail(dir.path(), &mixed_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["c.txt", "notes.txt"]);
        let mixed_diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
        let mixed_hunks = text_hunks(&mixed_diff, "notes.txt");
        assert_eq!(mixed_hunks.len(), 1);
        assert_eq!(
            line_texts(&mixed_hunks[0], DiffLineKind::Added),
            vec!["eleventh changed"]
        );
        assert_eq!(after.working_copy, mixed_id);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
            new_notes
        );
        assert!(dir.path().join("b.txt").exists());
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn squash_into_pulls_changes_forward_into_a_descendant() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        let base_tree = file_tree(&store, &[("f.txt", "eff\n"), ("g.txt", "gee\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base pair", base_tree);
        let top_tree = file_tree(
            &store,
            &[("f.txt", "eff\n"), ("g.txt", "gee\n"), ("t.txt", "tee\n")],
        );
        let top = write_commit_with_tree(&mut tx, vec![base.id().clone()], "top work", top_tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &top)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up forward move")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let base_id = node_by_description(&before, "base pair").id.clone();
        let top_id = before.working_copy.clone();

        // Move f.txt up into the descendant: the destination is rebased
        // onto the rewritten source first, then takes the content.
        let outcome = backend
            .squash_into(dir.path(), &base_id, &[SplitSelection::whole("f.txt")], &top_id)
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!("Moved 1 file from {base_id} into {top_id}")
        );
        assert_eq!(outcome.target_change.as_deref(), Some(base_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        let detail = backend.change_detail(dir.path(), &base_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["g.txt"]);
        let detail = backend.change_detail(dir.path(), &top_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["f.txt", "t.txt"]);
        assert_eq!(after.working_copy, top_id);
        assert_eq!(std::fs::read_to_string(dir.path().join("f.txt")).unwrap(), "eff\n");
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn squash_into_full_selection_abandons_the_source() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();

        // A sibling destination, so "bookmarks land on the parent" is
        // distinguishable from "bookmarks follow the destination".
        let base_tree = file_tree(&store, &[("x.txt", "x\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id.clone()], "feat: base", base_tree);
        let src_tree = file_tree(&store, &[("x.txt", "x\n"), ("y.txt", "y\n")]);
        let src = write_commit_with_tree(&mut tx, vec![base.id().clone()], "src: adds y", src_tree);
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("topic"),
            RefTarget::normal(src.id().clone()),
        );
        let wc = write_commit_with_tree(
            &mut tx,
            vec![src.id().clone()],
            "",
            file_tree(&store, &[("x.txt", "x\n"), ("y.txt", "y\n"), ("w.txt", "w\n")]),
        );
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
        let side_tree = file_tree(&store, &[("s.txt", "s\n")]);
        write_commit_with_tree(&mut tx, vec![root_commit_id], "side: dest", side_tree);
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up full squash-into")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let base_id = node_by_description(&before, "feat: base").id.clone();
        let src_id = node_by_description(&before, "src: adds y").id.clone();
        let side_id = node_by_description(&before, "side: dest").id.clone();

        let outcome = backend
            .squash_into(dir.path(), &src_id, &[SplitSelection::whole("y.txt")], &side_id)
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!(
                "Moved everything in {src_id} into {side_id}; \
                 the emptied change was abandoned"
            )
        );
        // The source is gone, so the selection follows the destination.
        assert_eq!(outcome.target_change.as_deref(), Some(side_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        // The emptied source is abandoned: its child reparents onto the
        // parent, and — unlike an explicit abandon, which deletes them —
        // its bookmark moves to the parent, like the CLI.
        assert!(!after.nodes.iter().any(|n| n.id == src_id));
        let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
        assert_eq!(topic.target, base_id);
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.parents, vec![base_id]);
        assert_eq!(after.working_copy, wc_id);

        // The destination took the content and the folded description,
        // destination first — the same combining as squash_change.
        let side = node_by_description(&after, "side: dest\n\nsrc: adds y");
        assert_eq!(side.id, side_id);
        let detail = backend.change_detail(dir.path(), &side_id).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec!["s.txt", "y.txt"]);

        // The moved content left the working copy's line of history, so
        // its files updated on disk: y.txt is gone, the wc's own file stays.
        assert!(!dir.path().join("y.txt").exists());
        assert!(dir.path().join("w.txt").exists());
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn squash_into_refusals_record_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let store = repo.store().clone();
        let mut tx = repo.start_transaction();
        let base_tree = file_tree(&store, &[("a.txt", "aaa\n")]);
        let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
        let tree = file_tree(&store, &[("a.txt", "aaa\n"), ("b.txt", "bbb\n")]);
        let mixed = write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed", tree);
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("set up squash-into refusals")).unwrap();
        check_out_working_copy(dir.path());

        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();
        let mixed_id = snapshot.working_copy.clone();
        let base_id = node_by_description(&snapshot, "base").id.clone();
        let root_id = snapshot
            .nodes
            .iter()
            .find(|n| n.kind == NodeKind::Immutable)
            .unwrap()
            .id
            .clone();

        let err = backend
            .squash_into(dir.path(), &mixed_id, &[SplitSelection::whole("b.txt")], &mixed_id)
            .unwrap_err();
        assert!(err.to_string().contains("into itself"), "got {err}");
        let err = backend
            .squash_into(dir.path(), &mixed_id, &[SplitSelection::whole("zz.txt")], &base_id)
            .unwrap_err();
        assert!(err.to_string().contains("none of the selected files"), "got {err}");
        let err = backend
            .squash_into(dir.path(), &mixed_id, &[], &base_id)
            .unwrap_err();
        assert!(err.to_string().contains("none of the selected files"), "got {err}");
        // Both ends must be mutable: the destination is rewritten too.
        let err = backend
            .squash_into(dir.path(), &mixed_id, &[SplitSelection::whole("b.txt")], &root_id)
            .unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");
        let err = backend
            .squash_into(dir.path(), &root_id, &[SplitSelection::whole("a.txt")], &mixed_id)
            .unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");
        // Stale hunk coordinates mean the change moved under the panel.
        let err = backend
            .squash_into(
                dir.path(),
                &mixed_id,
                &[SplitSelection {
                    path: "b.txt".to_owned(),
                    hunks: Some(vec![SplitHunk {
                        old_start: 999,
                        new_start: 999,
                        old_lines: 1,
                        new_lines: 1,
                        lines: None,
                    }]),
                }],
                &base_id,
            )
            .unwrap_err();
        assert!(err.to_string().contains("no longer matches"), "got {err}");

        assert_eq!(
            backend.open(dir.path()).unwrap().operations[0].description,
            "set up squash-into refusals"
        );
    }

    #[test]
    fn rebase_preview_sees_hidden_descendants_without_touching_the_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let (ours, theirs, child) = build_conflicted_repo(root, &backend);
        backend.undo(root).unwrap();
        backend.edit_change(root, &theirs).unwrap();
        let before = backend
            .open_with(
                root,
                &SnapshotView::Custom {
                    revset: format!("{theirs} | {ours}"),
                },
            )
            .unwrap();
        assert!(!before.nodes.iter().any(|node| node.id == child));
        let op = &before.operations[0].id;
        let check = |from: &str, onto: &str, stack| {
            backend
                .preview_rebase(
                    root,
                    op,
                    &RebaseRequest::single(from, &[onto.into()], stack),
                )
                .unwrap()
                .unwrap()
        };
        let preview = check(&theirs, &ours, true);
        assert_eq!(preview.descendants, 1);
        assert!(preview.includes_working_copy);
        let swap = check(&theirs, &child, false);
        assert_eq!(swap.descendants, 1);
        assert_eq!(backend.open(root).unwrap().operations, before.operations);
        assert_eq!(
            std::fs::read_to_string(root.join("notes.txt")).unwrap(),
            "theirs\n"
        );
        std::fs::write(root.join("saved"), "after the preview").unwrap();
        assert!(backend
            .rebase_at_operation(
                root,
                &RebaseRequest::single(&theirs, std::slice::from_ref(&ours), true),
                Some(op)
            )
            .unwrap_err()
            .to_string()
            .contains("check the rebase again"));
        assert_eq!(
            std::fs::read_to_string(root.join("saved")).unwrap(),
            "after the preview"
        );
        backend.rebase_change(root, &theirs, &ours).unwrap();
        assert!(backend
            .preview_rebase(root, op, &RebaseRequest::single(&theirs, &[ours], true))
            .is_err());
        assert_eq!(
            backend
                .open(root)
                .unwrap()
                .nodes
                .iter()
                .filter(|n| n.has_conflict)
                .count(),
            2
        );
    }

    #[test]
    fn rebase_insertion_checks_the_other_stack_and_undo_restores_both() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        let backend = test_backend();
        let (ours, theirs, child) = build_conflicted_repo(path, &backend);
        backend.undo(path).unwrap();
        backend.edit_change(path, &child).unwrap();
        let trunk = backend.open(path).unwrap().trunk_target.unwrap();
        for (mode, dest) in [(RebaseMode::Before, &theirs), (RebaseMode::After, &trunk)] {
            let before = backend.open(path).unwrap();
            let op = &before.operations[0].id;
            let request = RebaseRequest {
                sources: vec![ours.clone()],
                destinations: vec![dest.clone()],
                mode,
            };
            let preview = backend.preview_rebase(path, op, &request).unwrap().unwrap();
            assert_eq!(preview.descendants, 2);
            assert!(preview.includes_working_copy);
            let outcome = backend
                .rebase_at_operation(path, &request, Some(op))
                .unwrap();
            assert!(outcome.summary.contains(mode.preposition()));
            let after = backend.open(path).unwrap();
            assert_eq!(after.operations.len(), before.operations.len() + 1);
            let node = |id: &str| after.nodes.iter().find(|n| n.id == id).unwrap();
            assert_eq!(node(&theirs).parents, std::slice::from_ref(&ours));
            assert!(node(&theirs).has_conflict && node(&child).has_conflict);
            assert_eq!(node(&ours).parents, std::slice::from_ref(&trunk));
            backend.undo(path).unwrap();
            assert_eq!(backend.open(path).unwrap().nodes, before.nodes);
        }
        let before = backend.open(path).unwrap();
        let request = RebaseRequest {
            sources: vec![ours],
            destinations: vec![trunk],
            mode: RebaseMode::Before,
        };
        assert!(matches!(
            backend.rebase_at_operation(path, &request, None),
            Err(BackendError::ImmutableChange(_))
        ));
        assert_eq!(backend.open(path).unwrap().operations, before.operations);
    }

    #[test]
    fn insert_after_includes_siblings_outside_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        build_test_repo(path);
        let backend = test_backend();
        let initial = backend.open(path).unwrap();
        backend
            .describe(path, &initial.working_copy, "keep this child")
            .unwrap();
        let trunk = initial.trunk_target.unwrap();
        let other = backend
            .new_change(path, &trunk)
            .unwrap()
            .target_change
            .unwrap();
        let before = backend.open(path).unwrap();
        let side = node_by_description(&before, "wip: side experiment")
            .id
            .clone();
        let feature = node_by_description(&before, "feat: first change")
            .id
            .clone();
        let filtered = backend
            .open_with(
                path,
                &SnapshotView::Custom {
                    revset: format!("{side} | {trunk}"),
                },
            )
            .unwrap();
        assert!(!filtered.nodes.iter().any(|n| n.id == feature));
        let request = RebaseRequest {
            sources: vec![side.clone()],
            destinations: vec![trunk],
            mode: RebaseMode::After,
        };
        let op = &filtered.operations[0].id;
        let preview = backend.preview_rebase(path, op, &request).unwrap().unwrap();
        assert_eq!(preview.descendants, 3);
        backend
            .rebase_at_operation(path, &request, Some(op))
            .unwrap();
        let after = backend.open(path).unwrap();
        for id in [feature, other] {
            assert_eq!(
                after.nodes.iter().find(|n| n.id == id).unwrap().parents,
                std::slice::from_ref(&side)
            );
        }
    }

    #[test]
    fn rebase_range_keeps_its_order_and_leaves_unselected_children_on_the_old_base() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        build_test_repo(path);
        let backend = test_backend();
        let before = backend.open(path).unwrap();
        let lower = node_by_description(&before, "feat: first change")
            .id
            .clone();
        let dest = node_by_description(&before, "wip: side experiment")
            .id
            .clone();
        let old = before.trunk_target.unwrap();
        let upper = before.working_copy;
        backend.describe(path, &upper, "upper").unwrap();
        let child = backend
            .new_change(path, &upper)
            .unwrap()
            .target_change
            .unwrap();
        let before = backend.open(path).unwrap();
        let op = &before.operations[0].id;
        let mut plan = RebaseRequest {
            sources: vec![upper.clone(), lower.clone()],
            destinations: vec![upper.clone()],
            mode: RebaseMode::Only,
        };
        assert!(backend.rebase_at_operation(path, &plan, Some(op)).is_err());
        plan.destinations = vec![dest.clone()];
        let preview = backend.preview_rebase(path, op, &plan).unwrap().unwrap();
        assert_eq!(preview.descendants, 1);
        assert!(preview.includes_working_copy);
        backend.rebase_at_operation(path, &plan, Some(op)).unwrap();
        let after = backend.open(path).unwrap();
        assert_eq!(after.operations.len(), before.operations.len() + 1);
        let parent = |id: &str| after.nodes.iter().find(|n| n.id == id).unwrap().parents[0].clone();
        assert_eq!(parent(&lower), dest);
        assert_eq!(parent(&upper), lower);
        assert_eq!(parent(&child), old);
        backend.undo(path).unwrap();
        assert_eq!(backend.open(path).unwrap().nodes, before.nodes);
    }

    #[test]
    fn rebase_change_moves_stack_onto_destination() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let side_id = node_by_description(&before, "wip: side experiment").id.clone();

        let outcome = backend.rebase_change(dir.path(), &feature_id, &side_id).unwrap();
        assert_eq!(
            outcome.summary,
            format!("Rebased {feature_id} and 1 descendant onto {side_id}")
        );
        assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        let feature = node_by_description(&after, "feat: first change");
        assert_eq!(feature.parents, vec![side_id.clone()]);
        // The working copy followed its parent; same change, new commit.
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.parents, vec![feature_id.clone()]);
        assert_eq!(after.working_copy, wc_id);
        // The bookmark rides the rewrite: same change, so no move effect.
        let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
        assert_eq!(bookmark.target, feature_id);
        let op = &after.operations[0];
        assert!(op.description.starts_with("rebase commit "));
        assert!(op.description.ends_with(" and descendants"));
        assert!(op.effects.is_empty(), "got {:?}", op.effects);
        assert_eq!(op.id, outcome.operation_id.unwrap());
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn rebase_allows_immutable_destinations_and_skips_in_place() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
        let side_id = node_by_description(&before, "wip: side experiment").id.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        // Rebasing onto trunk — an immutable destination — is the canonical
        // way to restack work; only the source must be mutable.
        let outcome = backend.rebase_change(dir.path(), &side_id, &trunk_id).unwrap();
        assert_eq!(outcome.summary, format!("Rebased {side_id} onto {trunk_id}"));
        let after = backend.open(dir.path()).unwrap();
        let side = node_by_description(&after, "wip: side experiment");
        assert_eq!(side.parents, vec![trunk_id.clone()]);

        // Already on the destination: like the CLI, nothing is recorded.
        let ops_before = after.operations.len();
        let outcome = backend.rebase_change(dir.path(), &feature_id, &trunk_id).unwrap();
        assert!(outcome.operation_id.is_none());
        assert_eq!(outcome.summary, format!("{feature_id} is already on {trunk_id}"));
        let unchanged = backend.open(dir.path()).unwrap();
        assert_eq!(unchanged.operations.len(), ops_before);
    }

    #[test]
    fn rebase_refuses_immutable_sources_self_and_cycles() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();
        let wc_id = snapshot.working_copy.clone();
        let trunk_id = node_by_description(&snapshot, "release: cut 1.0").id.clone();
        let side_id = node_by_description(&snapshot, "wip: side experiment").id.clone();
        let feature_id = node_by_description(&snapshot, "feat: first change").id.clone();

        let err = backend.rebase_change(dir.path(), &trunk_id, &side_id).unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");
        let err = backend
            .rebase_change(dir.path(), &feature_id, &feature_id)
            .unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
        // The working copy descends from the feature change: a cycle.
        let err = backend.rebase_change(dir.path(), &feature_id, &wc_id).unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
        let err = backend
            .rebase_change(dir.path(), &feature_id, "kkkkkkkkkkkkkkkk")
            .unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)), "got {err:?}");

        // Nothing was recorded.
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations[0].description, "set up test stack");
    }

    #[test]
    fn move_change_extracts_single_change() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let side_id = node_by_description(&before, "wip: side experiment").id.clone();

        // Move only the feature change onto the side stack: its descendant
        // (the working copy) stays behind, reparented onto trunk.
        let outcome = backend.move_change(dir.path(), &feature_id, &side_id).unwrap();
        assert_eq!(outcome.summary, format!("Moved {feature_id} onto {side_id}"));
        assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        let feature = node_by_description(&after, "feat: first change");
        assert_eq!(feature.parents, vec![side_id]);
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.parents, vec![trunk_id]);
        let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
        assert_eq!(bookmark.target, feature_id);
        let op = &after.operations[0];
        assert!(op.description.starts_with("rebase commit "));
        assert!(!op.description.contains("descendants"));
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn move_change_onto_descendant_swaps_order() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        // trunk ── feature ── wc becomes trunk ── wc ── feature: moving a
        // change onto its own descendant is how adjacent changes swap.
        let outcome = backend.move_change(dir.path(), &feature_id, &wc_id).unwrap();
        assert_eq!(outcome.summary, format!("Moved {feature_id} onto {wc_id}"));

        let after = backend.open(dir.path()).unwrap();
        let feature = node_by_description(&after, "feat: first change");
        assert_eq!(feature.parents, vec![wc_id.clone()]);
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.parents, vec![trunk_id]);
        assert_eq!(after.working_copy, wc_id);
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn move_change_already_in_place_still_extracts_descendants() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        // The feature change already sits on trunk, but a lone move still
        // reparents its descendants off it — exactly the CLI's behavior.
        let outcome = backend.move_change(dir.path(), &feature_id, &trunk_id).unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(
            outcome.summary,
            format!("Moved 1 descendant of {feature_id} onto {trunk_id}")
        );
        let after = backend.open(dir.path()).unwrap();
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.parents, vec![trunk_id.clone()]);

        // With nothing left to extract, the same move records nothing.
        let outcome = backend.move_change(dir.path(), &feature_id, &trunk_id).unwrap();
        assert!(outcome.operation_id.is_none());
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn several_destinations_become_the_parents_in_order() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let side_id = node_by_description(&before, "wip: side experiment").id.clone();
        let rebase = |destinations: [&String; 2], with_descendants| {
            backend
                .rebase_onto_destinations(
                    dir.path(),
                    &feature_id,
                    &destinations.map(String::clone),
                    with_descendants,
                )
                .unwrap()
        };
        let parents = |id: &str| {
            let snapshot = backend.open(dir.path()).unwrap();
            (node_with_id(&snapshot, id).parents.clone(), snapshot.operations.len())
        };

        // The change keeps its parent and takes a second, in one
        // operation: it is a merge, and its descendant is still on it.
        let outcome = rebase([&trunk_id, &side_id], true);
        assert_eq!(
            outcome.summary,
            format!("Rebased {feature_id} and 1 descendant onto {trunk_id} and {side_id}")
        );
        let (merged, operations) = parents(&feature_id);
        assert_eq!(merged, [trunk_id.clone(), side_id.clone()]);
        assert_eq!(operations, before.operations.len() + 1);
        assert_eq!(parents(&wc_id).0, vec![feature_id.clone()]);

        // Moving the other side under trunk changes this merge's ancestry.
        let op = backend.open(dir.path()).unwrap().operations[0].id.clone();
        let preview = backend
            .preview_rebase(
                dir.path(),
                &op,
                &RebaseRequest::single(&side_id, std::slice::from_ref(&trunk_id), true),
            )
            .unwrap()
            .unwrap();
        assert_eq!(preview.descendants, 2);

        // The same parents in the same order: nothing to do, as in the
        // CLI. In the other order it is another merge.
        assert!(rebase([&trunk_id, &side_id], true).operation_id.is_none());
        assert_eq!(parents(&feature_id).1, operations);
        rebase([&side_id, &trunk_id], true);
        assert_eq!(parents(&feature_id).0, [side_id.clone(), trunk_id.clone()]);

        // Alone, the merge takes its new parents and its descendant stays
        // behind on the ones it had.
        let outcome = rebase([&trunk_id, &side_id], false);
        assert_eq!(
            outcome.summary,
            format!("Moved {feature_id} onto {trunk_id} and {side_id}")
        );
        assert_eq!(parents(&feature_id).0, [trunk_id.clone(), side_id.clone()]);
        assert_eq!(parents(&wc_id).0, [side_id, trunk_id]);
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn several_destinations_that_cannot_be_a_merge_s_parents_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let side_id = node_by_description(&before, "wip: side experiment").id.clone();
        let root_id = {
            let (_workspace, repo) = backend.load_repo_at_head(dir.path()).unwrap();
            node_id(repo.as_ref(), &repo.store().root_commit().block_on())
        };
        let refused = |destinations: &[&String], with_descendants| {
            let destinations: Vec<String> = destinations.iter().map(|d| (*d).clone()).collect();
            let err = backend
                .rebase_onto_destinations(dir.path(), &feature_id, &destinations, with_descendants)
                .unwrap_err();
            let after = backend.open(dir.path()).unwrap();
            assert_eq!(after.operations[0].id, before.operations[0].id, "{err}: recorded nothing");
            match err {
                BackendError::MutationFailed(reason) => reason,
                other => panic!("refused another way: {other:?}"),
            }
        };

        assert_eq!(refused(&[], true), "a merge needs at least two parents");
        assert_eq!(
            refused(&[&side_id, &side_id], true),
            format!("{side_id} is named twice; a merge takes each parent once")
        );
        // One destination may be the root; a merge's parent may not.
        assert_eq!(
            refused(&[&side_id, &root_id], true),
            "the root commit cannot be a parent of a merge"
        );
        assert_eq!(
            refused(&[&side_id, &feature_id], false),
            format!("cannot rebase {feature_id} onto itself")
        );
        // The working copy is on the change: a cycle when it comes along.
        assert_eq!(
            refused(&[&side_id, &wc_id], true),
            format!("cannot rebase {feature_id} onto its own descendant {wc_id}")
        );
    }

    #[test]
    fn mutations_snapshot_the_dirty_working_copy_first() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_workspace, _repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "remember this\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "scratch\n").unwrap();

        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let old_wc = before.working_copy.clone();

        backend.new_change(dir.path(), &old_wc).unwrap();

        let after = backend.open(dir.path()).unwrap();
        // The on-disk edits were snapshotted into the old working copy as a
        // separate operation before the new change was created on top — they
        // belong to the change the user was on, not the new empty one.
        assert_ne!(after.working_copy, old_wc);
        let old_node = after.nodes.iter().find(|n| n.id == old_wc).expect("old wc kept");
        assert!(!old_node.is_empty);
        let detail = backend.change_detail(dir.path(), &old_wc).unwrap();
        let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
        assert_eq!(paths, vec![".gitignore", "notes.txt"], "ignored file stays untracked");
        let new_detail = backend.change_detail(dir.path(), &after.working_copy).unwrap();
        assert!(new_detail.files.is_empty());

        assert_eq!(after.operations[0].description, "new empty commit");
        assert_eq!(after.operations[1].description, "snapshot working copy");
        assert!(after.operations[1].is_snapshot);
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn create_bookmark_on_mutable_and_immutable_changes() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();

        let outcome = backend.create_bookmark(dir.path(), "topic", &wc_id).unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, format!("Created topic on {wc_id}"));
        assert_eq!(outcome.target_change.as_deref(), Some(wc_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
        assert_eq!(topic.target, wc_id);
        assert_eq!(topic.sync, SyncState::LocalOnly);
        assert!(!topic.is_trunk);
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert!(wc_node.bookmarks.contains(&"topic".to_owned()));
        let op = &after.operations[0];
        assert!(op.description.starts_with("create bookmark topic pointing to commit "));
        let labels: Vec<&str> = op.effects.iter().map(|e| e.label.as_str()).collect();
        assert_eq!(labels, ["topic created"]);

        // Bookmarking an immutable change is allowed — nothing is rewritten.
        backend.create_bookmark(dir.path(), "release-1.0", &trunk_id).unwrap();
        let after = backend.open(dir.path()).unwrap();
        let release = after.bookmarks.iter().find(|b| b.name == "release-1.0").unwrap();
        assert_eq!(release.target, trunk_id);

        // Refusals: taken names, unusable names, unknown targets.
        let err = backend.create_bookmark(dir.path(), "topic", &wc_id).unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
        for bad in ["", "my topic", "feature@origin", "ref:name"] {
            let err = backend.create_bookmark(dir.path(), bad, &wc_id).unwrap_err();
            assert!(matches!(err, BackendError::MutationFailed(_)), "{bad:?} got {err:?}");
        }
        let err = backend
            .create_bookmark(dir.path(), "ghost", "kkkkkkkkkkkkkkkk")
            .unwrap_err();
        assert!(matches!(err, BackendError::ChangeMissing(_)));
    }

    #[test]
    fn move_bookmark_reports_direction_and_noop() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
        let side_id = node_by_description(&before, "wip: side experiment").id.clone();

        // feature-a starts on the feature change; the working copy is its
        // child, so this is a plain forward move.
        let outcome = backend.move_bookmark(dir.path(), "feature-a", &wc_id).unwrap();
        assert_eq!(outcome.summary, format!("Moved feature-a to {wc_id}"));
        let after = backend.open(dir.path()).unwrap();
        let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
        assert_eq!(bookmark.target, wc_id);
        assert!(after.operations[0]
            .description
            .starts_with("point bookmark feature-a to commit "));
        let labels: Vec<&str> = after.operations[0]
            .effects
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert_eq!(labels, ["feature-a moved"]);

        // Backwards (to an ancestor) and sideways (to an unrelated stack)
        // are allowed; the summary names the direction.
        let outcome = backend.move_bookmark(dir.path(), "feature-a", &trunk_id).unwrap();
        assert_eq!(outcome.summary, format!("Moved feature-a backwards to {trunk_id}"));
        let outcome = backend.move_bookmark(dir.path(), "feature-a", &side_id).unwrap();
        assert_eq!(outcome.summary, format!("Moved feature-a sideways to {side_id}"));

        // Moving to where it already points records nothing.
        let outcome = backend.move_bookmark(dir.path(), "feature-a", &side_id).unwrap();
        assert!(outcome.operation_id.is_none());

        let err = backend.move_bookmark(dir.path(), "missing", &wc_id).unwrap_err();
        assert!(matches!(err, BackendError::BookmarkMissing(_)), "got {err:?}");
    }

    #[test]
    fn rename_bookmark_keeps_target() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        let outcome = backend
            .rename_bookmark(dir.path(), "feature-a", "feature-b")
            .unwrap();
        assert_eq!(outcome.summary, "Renamed feature-a to feature-b");
        assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
        let renamed = after.bookmarks.iter().find(|b| b.name == "feature-b").unwrap();
        assert_eq!(renamed.target, feature_id);
        assert_eq!(
            after.operations[0].description,
            "rename bookmark feature-a to feature-b"
        );
        // At change granularity a rename is new-name-created, old-name-deleted.
        let labels: Vec<&str> = after.operations[0]
            .effects
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert_eq!(labels, ["feature-b created", "feature-a deleted"]);

        // Renaming over an existing name refuses; same name records nothing.
        let err = backend
            .rename_bookmark(dir.path(), "feature-b", "main")
            .unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
        let outcome = backend
            .rename_bookmark(dir.path(), "feature-b", "feature-b")
            .unwrap();
        assert!(outcome.operation_id.is_none());
        let err = backend
            .rename_bookmark(dir.path(), "feature-a", "feature-c")
            .unwrap_err();
        assert!(matches!(err, BackendError::BookmarkMissing(_)));
    }

    #[test]
    fn delete_bookmark_removes_local() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        let outcome = backend.delete_bookmark(dir.path(), "feature-a").unwrap();
        assert_eq!(outcome.summary, "Deleted feature-a");
        assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
        let feature = after.nodes.iter().find(|n| n.id == feature_id).unwrap();
        assert!(!feature.bookmarks.contains(&"feature-a".to_owned()));
        assert_eq!(after.operations[0].description, "delete bookmark feature-a");
        let labels: Vec<&str> = after.operations[0]
            .effects
            .iter()
            .map(|e| e.label.as_str())
            .collect();
        assert_eq!(labels, ["feature-a deleted"]);

        let err = backend.delete_bookmark(dir.path(), "feature-a").unwrap_err();
        assert!(matches!(err, BackendError::BookmarkMissing(_)));
    }

    #[test]
    fn revert_backs_out_one_operation_and_reverting_the_revert_redoes() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let wc_id = before.working_copy.clone();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();

        let described = backend.describe(dir.path(), &wc_id, "wip: described").unwrap();
        let described_op = described.operation_id.unwrap();
        // A later operation on top proves revert keeps what came after.
        backend.create_bookmark(dir.path(), "topic", &feature_id).unwrap();

        let reverted = backend.revert_operation(dir.path(), &described_op).unwrap();
        // The summary quotes the reverted operation's description verbatim —
        // the same text its timeline row shows (full commit hex, like the
        // CLI's op log).
        assert!(
            reverted.summary.starts_with("Reverted \u{201c}describe commit "),
            "got {}",
            reverted.summary
        );
        assert_eq!(reverted.target_change.as_deref(), Some(wc_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.description, "", "describe backed out");
        assert!(
            after.bookmarks.iter().any(|b| b.name == "topic"),
            "the later operation stays"
        );
        assert!(after.operations[0].description.starts_with("revert operation "));
        assert_eq!(after.operations[0].id, reverted.operation_id.clone().unwrap());

        // Reverting it again: the inverse is already in, nothing to record.
        let again = backend.revert_operation(dir.path(), &described_op).unwrap();
        assert!(again.operation_id.is_none());
        assert!(again.summary.ends_with("is already undone"), "got {}", again.summary);

        // Reverting the revert is redo.
        let redone = backend
            .revert_operation(dir.path(), &reverted.operation_id.unwrap())
            .unwrap();
        assert!(redone.operation_id.is_some());
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(
            after.nodes.iter().find(|n| n.id == wc_id).unwrap().description,
            "wip: described"
        );

        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn restore_rewinds_every_later_operation_and_checks_out_the_working_copy() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let baseline_op = before.operations[0].id.clone();
        assert_eq!(before.operations[0].description, "set up test stack");
        let wc_id = before.working_copy.clone();

        // Three later operations: a working-copy snapshot of an on-disk
        // edit, a describe, and a bookmark.
        std::fs::write(dir.path().join("notes.txt"), "draft\n").unwrap();
        backend.describe(dir.path(), &wc_id, "wip: described").unwrap();
        backend.create_bookmark(dir.path(), "topic", &wc_id).unwrap();

        let restored = backend.restore_operation(dir.path(), &baseline_op).unwrap();
        assert_eq!(restored.summary, "Restored to \u{201c}set up test stack\u{201d}");
        assert_eq!(restored.target_change.as_deref(), Some(wc_id.as_str()));

        let after = backend.open(dir.path()).unwrap();
        let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
        assert_eq!(wc_node.description, "");
        assert!(wc_node.is_empty, "the snapshotted edit unwound too");
        assert!(!after.bookmarks.iter().any(|b| b.name == "topic"));
        assert!(after.operations[0].description.starts_with("restore to operation "));
        // The restored working copy is checked out: the tracked file left
        // the tree, so it leaves the disk.
        assert!(!dir.path().join("notes.txt").exists());
        assert_workspace_fresh(dir.path());

        // Restoring to where the repo already stands records nothing.
        let current_op = after.operations[0].id.clone();
        let noop = backend.restore_operation(dir.path(), &current_op).unwrap();
        assert!(noop.operation_id.is_none());
        assert_eq!(noop.summary, "The repo is already in this state");

        let err = backend
            .restore_operation(dir.path(), "feedfacefeed")
            .unwrap_err();
        assert!(matches!(err, BackendError::OperationMissing(_)), "got {err:?}");
    }

    #[test]
    fn undo_and_redo_walk_the_clis_stacks() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let wc_id = backend.open(dir.path()).unwrap().working_copy;
        // The head operation's id and description, as the CLI reads them.
        let head = || {
            let (_, repo) = backend.load_repo_at_head(dir.path()).unwrap();
            let description = repo.operation().metadata().description.clone();
            (repo.op_id().hex(), description)
        };
        let wc_description = || {
            let snapshot = backend.open(dir.path()).unwrap();
            let wc = snapshot.nodes.iter().find(|n| n.id == wc_id).unwrap();
            wc.description.clone()
        };
        let (start, _) = head();
        backend.describe(dir.path(), &wc_id, "one").unwrap();
        let (one, one_label) = head();
        backend.describe(dir.path(), &wc_id, "two").unwrap();
        let (two, two_label) = head();

        // Each undo goes one further back.
        let undone = backend.undo(dir.path()).unwrap();
        assert_eq!(undone.summary, format!("Undid \u{201c}{two_label}\u{201d}"));
        assert_eq!(wc_description(), "one");
        let (first_undo, recorded) = head();
        assert_eq!(recorded, format!("undo: restore to operation {one}"));
        backend.undo(dir.path()).unwrap();
        assert_eq!(wc_description(), "");
        assert_eq!(head().1, format!("undo: restore to operation {start}"));

        // Redo comes forward the same way, one undo at a time, and then
        // has nothing left.
        let redone = backend.redo(dir.path()).unwrap();
        assert_eq!(redone.summary, format!("Redid \u{201c}{one_label}\u{201d}"));
        assert_eq!(wc_description(), "one");
        assert_eq!(head().1, format!("redo: restore to operation {first_undo}"));
        backend.redo(dir.path()).unwrap();
        assert_eq!(wc_description(), "two");
        assert_eq!(head().1, format!("redo: restore to operation {two}"));
        let nothing = backend.redo(dir.path()).unwrap();
        assert_eq!(nothing.operation_id, None);
        assert_eq!(nothing.summary, "Nothing to redo");
        assert_workspace_fresh(dir.path());
    }

    #[test]
    fn undo_and_redo_refuse_another_workspaces_operation() {
        use jj_lib::local_working_copy::LocalWorkingCopyFactory;

        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let second = tempfile::tempdir().unwrap();
        let (workspace, repo) = backend.load_repo_at_head(dir.path()).unwrap();
        pollster::block_on(Workspace::init_workspace_with_existing_repo(
            second.path(),
            workspace.repo_path(),
            &repo,
            &LocalWorkingCopyFactory {},
            WorkspaceName::new("second").to_owned(),
            Some(DEFAULT),
        ))
        .unwrap();
        let theirs = backend.open(second.path()).unwrap().working_copy;
        backend.describe(second.path(), &theirs, "theirs").unwrap();
        let head = || backend.load_repo_at_head(dir.path()).unwrap().1.op_id().clone();
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(snapshot.operations[0].workspace.as_deref(), Some("second"));
        let before = head();

        let err = backend.undo(dir.path()).unwrap_err();
        assert!(err.to_string().contains("performed in workspace second"), "{err}");
        assert_eq!(head(), before, "a refusal records nothing");
        backend.undo(second.path()).unwrap();
        let err = backend.redo(dir.path()).unwrap_err();
        assert!(
            matches!(err, BackendError::OtherWorkspace { verb: "redo", ref workspace, .. } if workspace == "second"),
            "{err}"
        );
        backend.redo(second.path()).unwrap();
    }

    #[test]
    fn revert_refuses_root_and_merge_operations() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();

        let root_op = snapshot
            .operations
            .iter()
            .find(|op| op.id.chars().all(|c| c == '0'))
            .expect("root operation within the op cap");
        let err = backend.revert_operation(dir.path(), &root_op.id).unwrap_err();
        assert!(
            err.to_string().contains("root operation"),
            "got {err:?}"
        );

        // Two transactions committed off the same operation leave two op
        // heads; the next load merges them into a multi-parent operation,
        // which has no single inverse.
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            dir.path(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let root_commit_id = repo.store().root_commit_id().clone();
        let mut tx1 = repo.start_transaction();
        write_commit(&mut tx1, vec![root_commit_id.clone()], "concurrent a");
        pollster::block_on(tx1.commit("concurrent op a")).unwrap();
        let mut tx2 = repo.start_transaction();
        write_commit(&mut tx2, vec![root_commit_id], "concurrent b");
        pollster::block_on(tx2.commit("concurrent op b")).unwrap();

        let merged = backend.open(dir.path()).unwrap();
        let head_op = &merged.operations[0];
        let err = backend.revert_operation(dir.path(), &head_op.id).unwrap_err();
        assert!(
            err.to_string().contains("merges concurrent operations"),
            "got {err:?}"
        );
    }

    /// Rewrites the side commit in two concurrent operations — the classic
    /// way divergence happens (two clients rewriting the same change) — and
    /// returns the shared change id the copies display.
    fn diverge_side_commit(root: &Path) -> String {
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            root,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let snapshot = test_backend().open(root).unwrap();
        let side_id = node_by_description(&snapshot, "wip: side experiment").id.clone();
        let side = resolve_change_commit(&repo, &side_id).unwrap();

        for (text, op) in [
            ("wip: side experiment (tuned)", "describe side one way"),
            ("wip: side experiment (rewritten)", "describe side the other way"),
        ] {
            let mut tx = repo.start_transaction();
            pollster::block_on(
                tx.repo_mut().rewrite_commit(&side).block_on().set_description(text).write(),
            )
            .unwrap();
            pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
            pollster::block_on(tx.commit(op)).unwrap();
        }
        side_id
    }

    #[test]
    fn divergent_change_surfaces_and_is_addressed_by_commit_id() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let change_id = diverge_side_commit(dir.path());

        // Both visible copies render, sharing the change id but each keyed
        // by its own forward-hex commit id, so every node id stays unique.
        let snapshot = backend.open(dir.path()).unwrap();
        let copies: Vec<&GraphNode> = snapshot.nodes.iter().filter(|n| n.is_divergent).collect();
        assert_eq!(copies.len(), 2, "both copies drawn");
        let (a, b) = (copies[0], copies[1]);
        assert_eq!(a.change_id, change_id);
        assert_eq!(b.change_id, change_id);
        assert_ne!(a.id, b.id);
        for copy in &copies {
            assert_eq!(copy.id, copy.commit_id, "divergent nodes key by commit id");
            assert!(copy.id.chars().all(|c| c.is_ascii_hexdigit()));
            // Both copies are the user's own: this divergence is theirs
            // to resolve, unlike a copy someone else's branch keeps.
            assert!(!copy.old_copies_held && copy.diverged_here());
        }
        // Everything else keeps the change-id key.
        let wc = snapshot
            .nodes
            .iter()
            .find(|n| n.id == snapshot.working_copy)
            .unwrap();
        assert!(!wc.is_divergent);
        assert_eq!(wc.id, wc.change_id);

        // Each copy is separately inspectable through its commit id.
        let diff = backend.change_diff(dir.path(), &a.id).unwrap();
        assert_eq!(diff.id, a.id);

        // Mutating by change id is ambiguous and refused; an explicit
        // commit id picks one side, and the outcome follows the rewritten
        // copy (its node id changed with the rewrite).
        let err = backend.describe(dir.path(), &change_id, "pick me").unwrap_err();
        assert!(err.to_string().contains("divergent"), "got {err:?}");
        let outcome = backend
            .describe(dir.path(), &a.id, "wip: side experiment (kept)")
            .unwrap();
        let after = backend.open(dir.path()).unwrap();
        let target = outcome.target_change.unwrap();
        let kept = after
            .nodes
            .iter()
            .find(|n| n.id == target)
            .expect("selection follows the rewritten copy");
        assert!(kept.is_divergent, "still two visible copies");
        assert_eq!(kept.description, "wip: side experiment (kept)");

        // The rewritten-away commit id refuses mutations (a stale click
        // must not resurrect a hidden commit and widen the divergence),
        // while the read path still serves it, like `jj show`.
        let err = backend.describe(dir.path(), &a.id, "too late").unwrap_err();
        assert!(err.to_string().contains("rewritten"), "got {err:?}");
        assert!(backend.change_diff(dir.path(), &a.id).is_ok());

        // Keep both by assigning just the selected commit a new change ID.
        let separate = |op: &str, id: &str| backend.edit_metadata(
            dir.path(), id, MetadataEdit::SeparateCopy { operation: op });
        assert!(separate(&snapshot.operations[0].id, &kept.id).is_err());
        let op = &after.operations[0].id;
        assert!(separate(op, &wc.id).is_err());
        let distinct = separate(op, &kept.id).unwrap().target_change.unwrap();
        let split = backend.open(dir.path()).unwrap();
        assert_eq!(split.nodes.len(), after.nodes.len());
        assert!(!split.nodes.iter().any(|n| n.is_divergent));
        assert_ne!(distinct, change_id);
        assert_eq!(
            node_by_description(&split, &kept.description).change_id,
            distinct
        );
        let other = split.nodes.iter().find(|n| n.id == change_id).unwrap();
        assert_eq!(other.commit_id, b.commit_id);
        backend.undo(dir.path()).unwrap();
        assert_eq!(backend.open(dir.path()).unwrap().nodes, after.nodes);

        // Abandoning the copy not wanted resolves the divergence: one
        // visible commit again, keyed by its change id.
        backend.abandon_change(dir.path(), &b.id).unwrap();
        let resolved = backend.open(dir.path()).unwrap();
        assert!(!resolved.nodes.iter().any(|n| n.is_divergent));
        let survivor = node_by_description(&resolved, "wip: side experiment (kept)");
        assert_eq!(survivor.id, change_id);
        assert_eq!(survivor.change_id, change_id);
    }

    /// Conflicts carry their file paths: the conflicted change lists the
    /// tree's unresolved entries, and a child that never touched the file
    /// inherits the same path even though its own diff has nothing to show.
    #[test]
    fn conflicted_changes_list_their_paths() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (ours_id, theirs_id, child_id) = build_conflicted_repo(dir.path(), &backend);
        let after = backend.open(dir.path()).unwrap();
        let by_node = |id: &str| {
            after
                .conflicts
                .iter()
                .find(|c| c.node_id.as_deref() == Some(id))
                .unwrap_or_else(|| panic!("conflict item for {id}"))
        };
        let theirs_item = by_node(&theirs_id);
        assert_eq!(theirs_item.kind, ConflictKind::File);
        assert_eq!(theirs_item.paths, vec!["notes.txt"]);
        assert_eq!(theirs_item.more_paths, 0);
        assert!(theirs_item.summary.contains("feat: theirs"), "got {}", theirs_item.summary);

        // The child never touched notes.txt — its parent-relative diff has
        // no entry for it — but its tree carries the unresolved conflict,
        // so the diff appends the file as a conflict-section entry.
        let child_item = by_node(&child_id);
        assert_eq!(child_item.paths, vec!["notes.txt"]);
        assert!(theirs_item.inherited.is_empty());
        assert_eq!(child_item.inherited["notes.txt"], theirs_id);
        let child_diff = backend.change_diff(dir.path(), &child_id).unwrap();
        let appended = child_diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
        assert!(appended.has_conflict);
        assert!(matches!(appended.content, FileDiffContent::Conflict { .. }));
        // The file list agrees with the diff, and the file the child
        // actually changes keeps its ordinary text diff.
        let child_detail = backend.change_detail(dir.path(), &child_id).unwrap();
        let listed = child_detail.files.iter().find(|f| f.path == "notes.txt").unwrap();
        assert!(listed.has_conflict);
        assert_eq!(listed.status, FileStatus::Modified);
        let readme = child_diff.files.iter().find(|f| f.path == "README.md").unwrap();
        assert!(matches!(readme.content, FileDiffContent::Text { .. }));
        for id in [&theirs_id, &child_id] {
            assert!(after.nodes.iter().find(|n| &n.id == id).unwrap().has_conflict);
        }
        assert!(!after.nodes.iter().find(|n| n.id == ours_id).unwrap().has_conflict);
    }

    /// The diff pane's conflict rendering: a conflicted file arrives as
    /// structural sections, each region showing every side as its diff
    /// from the base — what the take verbs call ours (side #1) and theirs
    /// (side #2).
    #[test]
    fn change_diff_renders_conflict_sections_for_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);

        let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
        let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
        assert!(file.has_conflict);
        let FileDiffContent::Conflict {
            sections,
            truncated,
            ..
        } = &file.content
        else {
            panic!("expected conflict content, got {:?}", file.content);
        };
        assert!(!truncated);
        assert_eq!(sections.len(), 1, "one region, no resolved runs: {sections:?}");
        let ConflictSection::Region { sides } = &sections[0] else {
            panic!("expected a region, got {:?}", sections[0]);
        };
        assert_eq!(sides.len(), 2);
        let texts = |side: &ConflictSideDiff| -> Vec<(DiffLineKind, String)> {
            side.lines
                .iter()
                .map(|l| (l.kind, l.segments.iter().map(|s| s.text.as_str()).collect()))
                .collect()
        };
        // Side #1 is the rebase destination ("ours"), side #2 the rebased
        // revision ("theirs") — both read against the one base.
        assert_eq!(
            texts(&sides[0]),
            vec![
                (DiffLineKind::Removed, "base".to_owned()),
                (DiffLineKind::Added, "ours".to_owned())
            ]
        );
        assert_eq!(
            texts(&sides[1]),
            vec![
                (DiffLineKind::Removed, "base".to_owned()),
                (DiffLineKind::Added, "theirs".to_owned())
            ]
        );
    }

    /// Long resolved runs around a conflict region trim to diff context
    /// with elision bands, so a big file with one conflict stays readable.
    #[test]
    fn conflict_sections_trim_resolved_context() {
        let dir = tempfile::tempdir().unwrap();
        // Twelve lines with one contested line in the middle: five resolved
        // above the region, six below.
        let numbered = |mid: &str| -> String {
            let mut s = String::new();
            for i in 1..=5 {
                s.push_str(&format!("l{i:02}\n"));
            }
            s.push_str(mid);
            s.push('\n');
            for i in 7..=12 {
                s.push_str(&format!("l{i:02}\n"));
            }
            s
        };
        let backend = test_backend();
        let (_, theirs_id, _) = conflicting_notes(
            dir.path(),
            &backend,
            &numbered("mid"),
            &numbered("ours-mid"),
            &numbered("theirs-mid"),
        );
        let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
        let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
        let FileDiffContent::Conflict { sections, .. } = &file.content else {
            panic!("expected conflict content, got {:?}", file.content);
        };
        let shape: Vec<String> = sections
            .iter()
            .map(|s| match s {
                ConflictSection::Resolved { lines } => format!("resolved:{}", lines.len()),
                ConflictSection::Elided { lines, .. } => format!("elided:{lines}"),
                ConflictSection::Region { sides } => format!("region:{}", sides.len()),
            })
            .collect();
        assert_eq!(
            shape,
            vec!["elided:2", "resolved:3", "region:2", "resolved:3", "elided:3"],
        );
        // The kept context is the run's region-facing flank.
        let ConflictSection::Resolved { lines } = &sections[1] else { unreachable!() };
        let texts: Vec<String> = lines
            .iter()
            .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(texts, vec!["l03", "l04", "l05"]);
    }

    fn three_sided_notes(root: &Path, backend: &JjBackend) -> (String, String) {
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, root, DEFAULT)).unwrap();
        let store = repo.store().clone();
        let root_commit_id = store.root_commit_id().clone();
        let mut tx = repo.start_transaction();
        let base = write_commit_with_tree(
            &mut tx,
            vec![root_commit_id],
            "base: shared notes",
            file_tree(&store, &[("notes.txt", "base\n")]),
        );
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(base.id().clone()));
        for (name, content) in [("a", "a\n"), ("b", "b\n"), ("c", "c\n")] {
            write_commit_with_tree(
                &mut tx,
                vec![base.id().clone()],
                &format!("feat: {name}"),
                file_tree(&store, &[("notes.txt", content)]),
            );
        }
        pollster::block_on(tx.commit("set up three siblings")).unwrap();
        let snap = backend.open(root).unwrap();
        let a_id = node_by_description(&snap, "feat: a").id.clone();
        let b_id = node_by_description(&snap, "feat: b").id.clone();
        let c_id = node_by_description(&snap, "feat: c").id.clone();
        backend.rebase_change(root, &b_id, &a_id).unwrap();
        backend.rebase_change(root, &c_id, &b_id).unwrap();

        (a_id, c_id)
    }

    #[test]
    fn resolve_regions_can_pick_the_third_side() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_, c_id) = three_sided_notes(dir.path(), &backend);
        let diff = backend.change_diff(dir.path(), &c_id).unwrap();
        let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
        let FileDiffContent::Conflict {
            sections,
            revision: Some(revision),
            ..
        } = &file.content
        else {
            panic!("expected conflict content, got {:?}", file.content);
        };
        let [ConflictSection::Region { sides }] = sections.as_slice() else {
            panic!()
        };
        assert_eq!(sides.len(), 3);
        let apply = |choice| {
            backend.resolve_regions(dir.path(), &c_id, "notes.txt", revision, &[Some(choice)])
        };
        assert!(apply(RegionChoice::Both).is_err());
        assert!(apply(RegionChoice::Base).is_err());
        apply(RegionChoice::Side(2)).unwrap();
        assert!(!backend.change_diff(dir.path(), &c_id).unwrap().files[0].has_conflict);
    }

    /// A bookmark moved to different targets in concurrent operations
    /// resolves to multiple candidates; the inbox item names them all and
    /// the bookmark list keeps an entry parked on the first.
    #[test]
    fn conflicted_bookmark_lists_its_candidate_targets() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let before = backend.open(dir.path()).unwrap();
        let feature_id = node_by_description(&before, "feat: first change").id.clone();
        let side_id = node_by_description(&before, "wip: side experiment").id.clone();

        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            dir.path(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let feature = resolve_change_commit(&repo, &feature_id).unwrap();
        let side = resolve_change_commit(&repo, &side_id).unwrap();
        for (commit, op) in [(&feature, "point release at feature"), (&side, "point release at side")]
        {
            let mut tx = repo.start_transaction();
            tx.repo_mut().set_local_bookmark_target(
                RefName::new("release"),
                RefTarget::normal(commit.id().clone()),
            );
            pollster::block_on(tx.commit(op)).unwrap();
        }

        let merged = backend.open(dir.path()).unwrap();
        let item = merged
            .conflicts
            .iter()
            .find(|c| c.kind == ConflictKind::Bookmark)
            .expect("bookmark conflict surfaced");
        assert_eq!(item.id, "bookmark-release");
        assert!(item.summary.contains("release"), "got {}", item.summary);
        let mut targets = item.targets.clone();
        targets.sort();
        let mut expected = vec![feature_id, side_id];
        expected.sort();
        assert_eq!(targets, expected);
        let bookmark = merged.bookmarks.iter().find(|b| b.name == "release").unwrap();
        assert!(item.targets.contains(&bookmark.target));

        let choose = |id: &str| backend.move_bookmark_at_operation(
            dir.path(), item.bookmark_name().unwrap(), id, Some(&merged.operations[0].id),
        );
        let moved = choose(&bookmark.target).unwrap();
        assert!(choose(&item.targets[1])
            .unwrap_err()
            .to_string()
            .contains("changed"));
        let resolved = backend.open(dir.path()).unwrap();
        assert!(!resolved.conflicts.iter().any(|c| c.id == item.id));
        assert_eq!(
            resolved
                .bookmarks
                .iter()
                .find(|b| b.name == "release")
                .unwrap()
                .target,
            bookmark.target
        );
        backend
            .revert_operation(dir.path(), moved.operation_id.as_deref().unwrap())
            .unwrap();
        assert!(backend.open(dir.path()).unwrap().conflicts.contains(item));
    }

    #[test]
    fn repo_config_overrides_immutable_heads() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        // Pin the feature bookmark immutable, like a team config would for
        // release branches. Its ancestors (trunk) become immutable with it.
        write_repo_config(
            dir.path(),
            "[revset-aliases]\n'immutable_heads()' = 'bookmarks(exact:\"feature-a\")'\n",
        );
        let backend = test_backend();
        let snapshot = backend.open(dir.path()).unwrap();

        assert_eq!(
            node_by_description(&snapshot, "feat: first change").kind,
            NodeKind::Immutable
        );
        assert_eq!(
            node_by_description(&snapshot, "release: cut 1.0").kind,
            NodeKind::Immutable
        );
        // The side stack and working copy stay mutable.
        assert_eq!(
            node_by_description(&snapshot, "wip: side experiment").kind,
            NodeKind::Mutable
        );
        let active = snapshot.workstreams.iter().find(|ws| ws.is_active).unwrap();
        assert_eq!(active.node_ids, vec![snapshot.working_copy.clone()]);

        // The same expression gates mutations.
        let feature_id = node_by_description(&snapshot, "feat: first change").id.clone();
        let err = backend.describe(dir.path(), &feature_id, "nope").unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)));
        backend
            .describe(dir.path(), &snapshot.working_copy, "wip: still allowed")
            .unwrap();
    }

    #[test]
    fn user_config_supplies_identity() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("config.toml");
        std::fs::write(
            &config_path,
            "user.name = \"Config User\"\nuser.email = \"config@example.com\"\n\
             operation.username = \"config-user\"\noperation.hostname = \"config-host\"\n",
        )
        .unwrap();
        let backend =
            JjBackend::with_user_config(UserConfigSource::Paths(vec![config_path]));

        let snapshot = backend.open(dir.path()).unwrap();
        backend
            .describe(dir.path(), &snapshot.working_copy, "wip: signed work")
            .unwrap();

        // The operation records the configured identity...
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations[0].user, "config-user@config-host");

        // ...and the rewritten commit's committer comes from user config
        // (the original author is preserved by the rewrite).
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            dir.path(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let wc_commit_id = repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap()
            .clone();
        let commit = repo.store().get_commit(&wc_commit_id).unwrap();
        assert_eq!(commit.committer().name, "Config User");
        assert_eq!(commit.committer().email, "config@example.com");
        assert_eq!(commit.author().name, "Test User");
    }

    #[test]
    fn conditional_user_config_applies_only_where_it_matches() {
        let dir = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        build_test_repo(other.path());
        // A scope names the repo's folder canonically, as the CLI matches it
        // (a macOS tempdir is behind the /var symlink); a second file's own
        // `--when` names a folder that holds neither repo.
        let config_dir = tempfile::tempdir().unwrap();
        let config_path = config_dir.path().join("config.toml");
        let elsewhere_path = config_dir.path().join("elsewhere.toml");
        std::fs::write(
            &config_path,
            format!(
                "user.name = \"Config User\"\nuser.email = \"config@example.com\"\n\
                 [[--scope]]\n--when.repositories = [{:?}]\nuser.email = \"scoped@example.com\"\n",
                dir.path().canonicalize().unwrap()
            ),
        )
        .unwrap();
        std::fs::write(
            &elsewhere_path,
            "--when.repositories = [\"/elsewhere\"]\nuser.email = \"elsewhere@example.com\"\n",
        )
        .unwrap();
        let backend =
            JjBackend::with_user_config(UserConfigSource::Paths(vec![config_path, elsewhere_path]));

        // The committer of the working copy a mutation rewrites.
        let committer_email = |root: &Path| {
            let snapshot = backend.open(root).unwrap();
            backend
                .describe(root, &snapshot.working_copy, "wip: work")
                .unwrap();
            let (_, repo) = backend.load_repo_at_head(root).unwrap();
            let wc_id = repo
                .view()
                .get_wc_commit_id(WorkspaceName::DEFAULT)
                .unwrap();
            let commit = repo.store().get_commit(wc_id).unwrap();
            commit.committer().email.clone()
        };
        assert_eq!(committer_email(dir.path()), "scoped@example.com");
        assert_eq!(committer_email(other.path()), "config@example.com");
    }

    #[test]
    fn broken_immutable_heads_alias_is_a_hard_error() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        let wc_id = backend.open(dir.path()).unwrap().working_copy;

        write_repo_config(
            dir.path(),
            "[revset-aliases]\n'immutable_heads()' = 'bookmarks(exact:'\n",
        );
        let err = backend.open(dir.path()).unwrap_err();
        assert!(matches!(err, BackendError::ConfigInvalid(_)), "got {err:?}");

        // Mutations refuse too: gating safety on a fallback the user
        // overrode would let Jiji rewrite what jj considers immutable.
        let err = backend.describe(dir.path(), &wc_id, "text").unwrap_err();
        assert!(matches!(err, BackendError::ConfigInvalid(_)), "got {err:?}");
    }

    #[test]
    fn refresh_records_working_copy_edits_then_converges() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();

        std::fs::write(dir.path().join("notes.txt"), "draft\n").unwrap();
        let snapshot = backend.refresh(dir.path()).unwrap();

        // The edit landed in `@` as the CLI's own snapshot operation...
        assert_eq!(snapshot.operations[0].description, "snapshot working copy");
        assert!(snapshot.operations[0].is_snapshot);
        let wc_node = snapshot
            .nodes
            .iter()
            .find(|n| n.id == snapshot.working_copy)
            .unwrap();
        assert!(!wc_node.is_empty);
        let detail = backend.change_detail(dir.path(), &snapshot.working_copy).unwrap();
        assert!(detail.files.iter().any(|f| f.path == "notes.txt"));

        // ...and an already-current repo records nothing and produces an
        // identical snapshot (what lets auto-refresh suppress republishing).
        let again = backend.refresh(dir.path()).unwrap();
        assert_eq!(again, snapshot);
    }

    /// Rewrites `@`'s tree out-of-band without updating the on-disk
    /// working-copy state — what a mutation from another workspace's client
    /// looks like to this one.
    fn make_workspace_stale(root: &Path) {
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            root,
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let wc_id = repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap()
            .clone();
        let wc_commit = repo.store().get_commit(&wc_id).unwrap();
        let tree = file_tree(repo.store(), &[("other.txt", "rewritten\n")]);
        let mut tx = repo.start_transaction();
        pollster::block_on(tx.repo_mut().rewrite_commit(&wc_commit).block_on().set_tree(tree).write())
            .unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("rewrite from elsewhere")).unwrap();
    }

    #[test]
    fn refresh_degrades_to_read_only_when_workspace_is_stale() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        make_workspace_stale(dir.path());

        // Refresh still answers — read-only, without syncing — while
        // mutations keep refusing until the workspace is updated.
        let snapshot = backend.refresh(dir.path()).unwrap();
        assert_eq!(snapshot.operations[0].description, "rewrite from elsewhere");
        let err = backend
            .describe(dir.path(), &snapshot.working_copy, "nope")
            .unwrap_err();
        assert!(matches!(err, BackendError::StaleWorkspace(_)), "got {err:?}");
    }

    #[test]
    fn stale_workspace_surfaces_in_snapshot_and_update_recovers_it() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();

        // A fresh repo reports a fresh current workspace and no stale item.
        let fresh = backend.open(dir.path()).unwrap();
        let current = fresh.workspaces.iter().find(|w| w.is_current).unwrap();
        assert!(current.is_default);
        assert!(!current.is_stale);
        assert!(fresh.conflicts.iter().all(|c| c.kind != ConflictKind::StaleWorkspace));

        check_out_working_copy(dir.path());
        make_workspace_stale(dir.path());

        // Detection: the summary flips and the inbox item names the current
        // workspace, pointing at the drawn working-copy row.
        let stale = backend.open(dir.path()).unwrap();
        assert!(stale.workspaces.iter().find(|w| w.is_current).unwrap().is_stale);
        let item = stale
            .conflicts
            .iter()
            .find(|c| c.kind == ConflictKind::StaleWorkspace)
            .unwrap();
        assert_eq!(item.workspace.as_deref(), Some("default"));
        assert_eq!(item.node_id.as_deref(), Some(stale.working_copy.as_str()));

        // An edit made while stale must survive the recovery.
        std::fs::write(dir.path().join("sneaky.txt"), "do not lose me\n").unwrap();

        let outcome = backend.update_stale_workspace(dir.path()).unwrap();
        assert_eq!(outcome.operation_id, None, "the checkout records no operation");
        assert!(
            outcome.summary.starts_with("Updated the workspace to"),
            "got {}",
            outcome.summary
        );

        // The repo's position is on disk now; the sneaky edit left the disk
        // (it is not part of the fresh tree) but was snapshotted into a
        // visible commit first, exactly like the CLI.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("other.txt")).unwrap(),
            "rewritten\n"
        );
        assert!(!dir.path().join("sneaky.txt").exists());
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            dir.path(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let sneaky = RepoPathBuf::from_internal_string("sneaky.txt").unwrap();
        let preserved = repo.view().heads().iter().any(|id| {
            let commit = repo.store().get_commit(id).unwrap();
            !pollster::block_on(commit.tree().path_value(&sneaky)).unwrap().is_absent()
        });
        assert!(preserved, "the stale working copy's edit was snapshotted");
        assert_workspace_fresh(dir.path());

        // The stale state cleared, and mutations work again. The rescued
        // stale copy is a visible sibling of the same change, so the change
        // is divergent and the outcome follows the checked-out copy by
        // commit id, the way a divergent copy is always addressed.
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(outcome.target_change.as_deref(), Some(after.working_copy.as_str()));
        assert!(!after.workspaces.iter().find(|w| w.is_current).unwrap().is_stale);
        assert!(after.conflicts.iter().all(|c| c.kind != ConflictKind::StaleWorkspace));
        backend.describe(dir.path(), &after.working_copy, "back to life").unwrap();

        // Running the recovery on a fresh workspace records nothing.
        let noop = backend.update_stale_workspace(dir.path()).unwrap();
        assert_eq!(noop.operation_id, None);
        assert_eq!(noop.summary, "The workspace is not stale");
    }

    #[test]
    fn update_stale_workspace_recovers_when_the_working_copy_operation_is_lost() {
        let dir = tempfile::tempdir().unwrap();
        build_test_repo(dir.path());
        let backend = test_backend();
        check_out_working_copy(dir.path());
        make_workspace_stale(dir.path());

        // Simulate `jj op abandon` + `jj util gc` of the operation the
        // working copy was last updated at: reparent the op chain past it,
        // then delete its object.
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            dir.path(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let lost_id = workspace.working_copy().operation_id().clone();
        let lost_op = pollster::block_on(repo.loader().load_operation(&lost_id)).unwrap();
        let dest = pollster::block_on(lost_op.parents()).unwrap().remove(0);
        let head = repo.operation().clone();
        let stats = pollster::block_on(op_walk::reparent_range(
            repo.op_store().as_ref(),
            std::slice::from_ref(&lost_op),
            std::slice::from_ref(&head),
            &dest,
        ))
        .unwrap();
        pollster::block_on(
            repo.op_heads_store()
                .update_op_heads(&[head.id().clone()], &stats.new_head_ids[0]),
        )
        .unwrap();
        std::fs::remove_file(
            dir.path().join(".jj/repo/op_store/operations").join(lost_id.hex()),
        )
        .unwrap();
        drop(repo);
        drop(workspace);

        // Detection reports the lost-operation flavor...
        let snapshot = backend.open(dir.path()).unwrap();
        let item = snapshot
            .conflicts
            .iter()
            .find(|c| c.kind == ConflictKind::StaleWorkspace)
            .unwrap();
        assert!(item.summary.contains("no longer has"), "got {}", item.summary);

        // ...and recovery parks the workspace's files in a recovery commit,
        // which is a real, undoable operation.
        let outcome = backend.update_stale_workspace(dir.path()).unwrap();
        assert!(outcome.operation_id.is_some());
        assert!(
            outcome.summary.starts_with("Recovered the workspace"),
            "got {}",
            outcome.summary
        );

        let after = backend.open(dir.path()).unwrap();
        assert_eq!(outcome.target_change.as_deref(), Some(after.working_copy.as_str()));
        let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
        assert!(
            wc_node.description.starts_with("RECOVERY COMMIT"),
            "got {}",
            wc_node.description
        );
        assert!(after.conflicts.iter().all(|c| c.kind != ConflictKind::StaleWorkspace));
        assert_workspace_fresh(dir.path());
    }

    /// Without a revision a new workspace starts where `revsets.workspace-add`
    /// resolves: here on the local `main`, which Jiji's `trunk()` falls back
    /// to where jj's falls back to `root()`. With one it starts on that
    /// change. Both operations are the open workspace's, as the CLI's are,
    /// and the folder opens as the new workspace.
    #[test]
    fn add_workspace_starts_where_revsets_workspace_add_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("repo");
        std::fs::create_dir(&root).unwrap();
        build_test_repo(&root);
        let backend = test_backend();
        let before = backend.open(&root).unwrap();
        assert_eq!(before.workspaces[0].path.as_deref(), root.to_str());
        let id = |description| node_by_description(&before, description).id.clone();
        let (trunk, feature) = (id("release: cut 1.0"), id("feat: first change"));
        let parents_of = |name: &str| {
            let snapshot = backend.open(&root).unwrap();
            let added = snapshot.workspaces.iter().find(|w| w.name == name).unwrap();
            let wc = added.working_copy_node.as_deref().unwrap();
            let node = snapshot.nodes.iter().find(|n| n.id == wc).unwrap();
            node.parents.clone()
        };

        let agent = base.join("repo-agent");
        backend.add_workspace(&root, "agent", &agent, None).unwrap();
        let after = backend.open(&root).unwrap();
        let added = after.workspaces.iter().find(|w| w.name == "agent").unwrap();
        assert_eq!(added.path.as_deref(), agent.to_str());
        assert_eq!(parents_of("agent"), [trunk]);
        let created = "create initial working-copy commit in workspace agent";
        assert_eq!(after.operations[0].description, created);
        assert_eq!(after.operations[1].description, "add workspace 'agent'");
        let (_, repo) = backend.load_repo_at_head(&root).unwrap();
        let earlier = pollster::block_on(repo.operation().parents()).unwrap();
        for op in [repo.operation(), &earlier[0]] {
            assert_eq!(op.metadata().workspace_name.as_deref(), Some(DEFAULT));
        }
        let opened = backend.open(&agent).unwrap().workspaces;
        assert!(opened.iter().any(|w| w.name == "agent" && w.is_current));
        assert_workspace_fresh(&agent);

        let review = base.join("repo-review");
        backend
            .add_workspace(&root, "review", &review, Some(&feature))
            .unwrap();
        assert_eq!(parents_of("review"), [feature]);
    }

    /// jj's refusals, each before anything is made or recorded.
    #[test]
    fn add_workspace_refuses_a_taken_name_a_full_folder_and_no_name() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir(&root).unwrap();
        build_test_repo(&root);
        let backend = test_backend();
        let (unmade, full) = (dir.path().join("unmade"), dir.path().join("full"));
        std::fs::create_dir(&full).unwrap();
        std::fs::write(full.join("notes.txt"), "mine\n").unwrap();
        let refusal = |name: &str, folder: &Path| {
            let refused = backend.add_workspace(&root, name, folder, None);
            refused.unwrap_err().to_string()
        };

        assert!(refusal("default", &unmade).contains("already a workspace"));
        assert!(refusal("full", &full).contains("not an empty folder"));
        assert!(refusal("", &unmade).contains("needs a name"));
        assert!(!unmade.exists());
        assert_eq!(std::fs::read_dir(&full).unwrap().count(), 1);
        let after = backend.open(&root).unwrap();
        assert_eq!(after.operations[0].description, "set up test stack");
        assert_eq!(after.workspaces.len(), 1);
    }

    /// In a colocated repository the new workspace is a Git worktree on the
    /// commit it starts from, with jj's folder ignored. Forgetting it takes
    /// it off the list and unlinks the worktree, and its files stay.
    #[test]
    fn colocated_add_makes_a_git_worktree_and_forget_unlinks_it() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("repo");
        std::fs::create_dir(&root).unwrap();
        let backend = test_backend();
        build_colocated_repo(&root, &backend);
        let agent = base.join("repo-agent");
        let listed = || git(&root, &["worktree", "list"]).contains(agent.to_str().unwrap());
        let file = || std::fs::read_to_string(agent.join("file.txt")).unwrap();

        backend.add_workspace(&root, "agent", &agent, None).unwrap();
        assert!(listed());
        let main = git(&root, &["rev-parse", "main"]);
        assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
        assert_eq!(git(&agent, &["status", "--porcelain"]), "");
        assert_eq!(file(), "one\n");

        let outcome = backend.forget_workspace(&root, "agent").unwrap();
        assert_eq!(outcome.summary, "Forgot workspace agent");
        let after = backend.open(&root).unwrap();
        assert_eq!(after.operations[0].description, "forget workspace agent");
        assert!(after.workspaces.iter().all(|w| w.name != "agent"));
        assert!(!listed());
        assert!(!agent.join(".git").exists());
        assert_eq!(file(), "one\n");

        std::fs::write(agent.join("file.txt"), "local edits\n").unwrap();
        backend.undo(&root).unwrap();
        assert!(listed());
        assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
        assert!(git(&agent, &["status", "--porcelain"]).contains("file.txt"));
        assert_eq!(file(), "local edits\n");
        backend.redo(&root).unwrap();
        assert!(!listed());
        assert!(!agent.join(".git").exists());
        assert_eq!(file(), "local edits\n");
        backend.revert_operation(&root, &outcome.operation_id.unwrap()).unwrap();
        assert!(listed());
        assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
        assert_eq!(file(), "local edits\n");

        let added = backend.open(&root).unwrap().operations[0].id.clone();
        backend.forget_workspace(&root, "agent").unwrap();
        std::fs::write(agent.join(".git"), "unrelated").unwrap();
        assert!(backend.undo(&root).is_err());
        assert_eq!(std::fs::read_to_string(agent.join(".git")).unwrap(), "unrelated");
        assert!(backend.open(&root).unwrap().workspaces.iter().all(|w| w.name != "agent"));
        std::fs::remove_file(agent.join(".git")).unwrap();
        backend.restore_operation(&root, &added).unwrap();
        assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
        assert_eq!(file(), "local edits\n");
    }

    #[test]
    fn init_colocated_takes_over_a_plain_git_repo() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let backend = test_backend();
        git(&root, &["init", "-q", "-b", "main"]);
        git(&root, &["config", "user.name", "Git User"]);
        git(&root, &["config", "user.email", "git@example.com"]);
        std::fs::write(root.join("readme.md"), "hello\n").unwrap();
        git(&root, &["add", "readme.md"]);
        git(&root, &["commit", "-q", "-m", "Initial commit"]);
        let head = git(&root, &["rev-parse", "HEAD"]);
        std::fs::create_dir(root.join("src")).unwrap();

        // Opening the repo, or a folder inside it, names the Git root.
        let err = backend.open(&root.join("src")).unwrap_err();
        match err {
            BackendError::GitRepoWithoutJj(git_root) => {
                assert_eq!(Path::new(&git_root), root.as_path())
            }
            other => panic!("expected GitRepoWithoutJj, got {other:?}"),
        }

        backend.init_colocated(&root).unwrap();
        assert_eq!(
            std::fs::read_to_string(root.join(".jj/.gitignore")).unwrap(),
            "/*\n"
        );
        // Git ignores jj's folder and still sees a clean checkout.
        assert_eq!(git(&root, &["status", "--porcelain"]), "");

        let snapshot = backend.refresh(&root).unwrap();
        let wc = snapshot
            .nodes
            .iter()
            .find(|n| n.id == snapshot.working_copy)
            .unwrap();
        assert!(wc.is_empty);
        let parent = snapshot
            .nodes
            .iter()
            .find(|n| wc.parents.contains(&n.id))
            .expect("the working copy sits on git HEAD");
        assert!(head.starts_with(&parent.commit_id), "{} vs {head}", parent.commit_id);
        assert_eq!(parent.description, "Initial commit");
        assert!(parent.bookmarks.iter().any(|b| b == "main"));

        let again = backend.init_colocated(&root).unwrap_err();
        assert!(again.to_string().contains("already has a .jj folder"));
    }

    #[test]
    fn init_colocated_refuses_folders_that_are_not_git_roots() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let err = backend.init_colocated(dir.path()).unwrap_err();
        assert!(err.to_string().contains("not the root of a Git repository"));
        assert!(!dir.path().join(".jj").exists());
    }

    /// Runs git against the colocated repo, like a user in a terminal.
    fn git(root: &Path, args: &[&str]) -> String {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(args)
            .output()
            .expect("git binary available");
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// A colocated repo built through real backend mutations (so git HEAD
    /// and refs are exported the way the app leaves them): `main` bookmark
    /// on a described "first change", with an empty working copy on top.
    /// Returns the first change's snapshot node id.
    fn build_colocated_repo(root: &Path, backend: &JjBackend) -> String {
        let settings = test_settings();
        let hash = gix::hash::Kind::Sha1;
        pollster::block_on(Workspace::init_colocated_git(
            &settings, root, DEFAULT, hash,
        ))
        .unwrap();
        // The backend loads its own settings (`UserConfigSource::None`), so
        // author identity has to come from repo config — like any real repo
        // has. Push refuses authorless commits, exactly like the CLI.
        write_repo_config(
            root,
            "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n",
        );
        std::fs::write(root.join("file.txt"), "one\n").unwrap();
        backend.refresh(root).unwrap();
        let first = backend.refresh(root).unwrap().working_copy;
        backend.describe(root, &first, "first change").unwrap();
        backend.create_bookmark(root, "main", &first).unwrap();
        backend.new_change(root, &first).unwrap();
        first
    }

    /// Jiji's writers to one repo take turns. A refresh (the watcher's)
    /// that starts while another writer holds the repo — here the test,
    /// standing in for a fetch that has moved git refs but not committed
    /// its operation yet — waits, then loads the head that writer
    /// committed. Racing instead, it would import the half-fetched refs as
    /// a sibling operation, and jj's reconcile of the two could rebase
    /// trunk.
    #[test]
    fn writers_to_one_repo_take_turns() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        let first_commit = {
            let snapshot = backend.open(dir.path()).unwrap();
            let short = &snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id;
            git(dir.path(), &["rev-parse", short])
        };

        let (write, workspace, repo) = backend.load_repo_for_write(dir.path()).unwrap();
        git(dir.path(), &["branch", "topic", &first_commit]);
        // Its own backend instance: the lock is process-wide.
        let refresher = std::thread::spawn({
            let path = dir.path().to_owned();
            move || test_backend().refresh(&path).unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!refresher.is_finished(), "the refresh waits for the writer");

        let mut tx = repo.start_transaction();
        let options = git_import_options(workspace.settings()).unwrap();
        pollster::block_on(git::import_refs(tx.repo_mut(), &options)).unwrap();
        pollster::block_on(tx.commit("fetch from git remote(s) origin")).unwrap();
        drop(write);

        let snapshot = refresher.join().unwrap();
        assert_eq!(
            snapshot.operations[0].description, "fetch from git remote(s) origin",
            "the refresh found the refs already imported and recorded nothing"
        );
        assert!(snapshot.bookmarks.iter().any(|b| b.name == "topic"));
    }

    #[test]
    fn refresh_imports_externally_moved_git_refs() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        let before = backend.open(dir.path()).unwrap();
        let first_commit = before
            .nodes
            .iter()
            .find(|n| n.id == first)
            .unwrap()
            .commit_id
            .clone();

        // A branch created by plain git appears as a bookmark on refresh.
        git(dir.path(), &["branch", "topic", &first_commit]);
        let snapshot = backend.refresh(dir.path()).unwrap();

        assert_eq!(snapshot.operations[0].description, "import git refs");
        let topic = snapshot
            .bookmarks
            .iter()
            .find(|b| b.name == "topic")
            .expect("externally-created branch imported");
        assert_eq!(topic.target, first);
        assert!(topic.is_local);
    }

    #[test]
    fn refresh_imports_externally_moved_git_head() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);

        // Stack a second described change so HEAD has somewhere to move
        // back from (git HEAD tracks the working copy's parent).
        std::fs::write(dir.path().join("two.txt"), "two\n").unwrap();
        let second = backend.refresh(dir.path()).unwrap().working_copy;
        backend.describe(dir.path(), &second, "second change").unwrap();
        backend.new_change(dir.path(), &second).unwrap();

        let before = backend.open(dir.path()).unwrap();
        let first_commit = before
            .nodes
            .iter()
            .find(|n| n.id == first)
            .unwrap()
            .commit_id
            .clone();

        // `git checkout` in a terminal moves HEAD and the on-disk files;
        // refresh imports it as a fresh working copy on the new HEAD.
        git(dir.path(), &["checkout", "--detach", &first_commit]);
        let snapshot = backend.refresh(dir.path()).unwrap();

        assert!(snapshot
            .operations
            .iter()
            .any(|op| op.description == "import git head"));
        let wc_node = snapshot
            .nodes
            .iter()
            .find(|n| n.id == snapshot.working_copy)
            .unwrap();
        assert_eq!(wc_node.parents, vec![first.clone()]);
        assert!(wc_node.is_empty);
        // git updated the files; nothing bogus was snapshotted into `@`.
        assert!(!dir.path().join("two.txt").exists());

        // The discardable old working copy was abandoned, not left behind
        // as a stray sibling of the second change.
        let second_node = snapshot.nodes.iter().find(|n| n.id == second).unwrap();
        let children: Vec<_> = snapshot
            .nodes
            .iter()
            .filter(|n| n.parents.contains(&second_node.id))
            .collect();
        assert!(children.is_empty(), "old empty wc abandoned: {children:?}");
    }

    #[test]
    fn mutations_import_externally_moved_git_refs_first() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        let before = backend.open(dir.path()).unwrap();
        let first_commit = before
            .nodes
            .iter()
            .find(|n| n.id == first)
            .unwrap()
            .commit_id
            .clone();

        git(dir.path(), &["branch", "topic", &first_commit]);
        backend
            .describe(dir.path(), &before.working_copy, "wip: described")
            .unwrap();

        // The import ran as its own operation before the describe, exactly
        // like the CLI does at the start of every command.
        let snapshot = backend.open(dir.path()).unwrap();
        assert!(snapshot.operations[0].description.starts_with("describe commit"));
        assert_eq!(snapshot.operations[1].description, "import git refs");
        assert!(snapshot.bookmarks.iter().any(|b| b.name == "topic"));
    }

    /// A bare git repo in its own directory, wired into the colocated
    /// fixture as the `origin` remote — pushes run against it over the
    /// file transport, no network or auth involved.
    fn add_bare_origin(root: &Path, bare: &Path) {
        add_bare_remote(root, bare, "origin");
    }

    /// Same, under any remote name — how the fetch tests build multi-remote
    /// shapes.
    fn add_bare_remote(root: &Path, bare: &Path, name: &str) {
        git(bare, &["init", "--bare", "--quiet"]);
        git(root, &["remote", "add", name, bare.to_str().unwrap()]);
    }

    /// Writes a new commit (empty tree) directly into a bare repo and
    /// points `branch` at it — how tests move a remote out-of-band without
    /// a second clone. Returns the full commit hex.
    fn bare_commit(bare: &Path, branch: &str, parent: &str, message: &str) -> String {
        let tree = git(bare, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let commit = git(
            bare,
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                message,
            ],
        );
        git(bare, &["update-ref", &format!("refs/heads/{branch}"), &commit]);
        commit
    }

    /// Full commit hex a bare repo's branch points at, `None` when the
    /// branch does not exist.
    fn bare_branch(bare: &Path, name: &str) -> Option<String> {
        let output = std::process::Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")])
            .output()
            .expect("git binary available");
        output
            .status
            .success()
            .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
    }

    #[test]
    fn snapshots_distinguish_push_destinations_from_fetch_urls() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        build_colocated_repo(root, &backend);
        let add = |key: &str, url: &str| git(root, &["config", "--add", key, url]);
        let remote = || backend.open(root).unwrap().git_remotes.remove(0);
        let url = "https://github.com/o/r.git";
        add("remote.origin.url", url);
        assert_eq!(remote(), GitRemote::new("origin", url));
        add(
            "url.git@github.com:me/.pushInsteadOf",
            "https://github.com/o/",
        );
        assert_eq!(
            remote().push_url.as_deref(),
            Some("git@github.com:me/r.git")
        );
        add("remote.origin.pushurl", "git@github.com:o/r.git");
        assert_eq!(remote().push_url.as_deref(), Some("git@github.com:o/r.git"));
        add("remote.origin.pushurl", "git@github.com:them/r.git");
        assert_eq!(remote().push_url, None);
    }

    #[test]
    fn push_creates_moves_and_deletes_remote_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let _first = build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());
        // `git.push` may be a list since jj 0.46.
        let identity = "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n";
        write_repo_config(dir.path(), &format!("{identity}git.push = [\"origin\"]\n"));

        // Pushing a new bookmark creates the remote branch and starts
        // tracking it; an immutable target (main is trunk) is fine — a
        // push rewrites nothing.
        let outcome = backend
            .push_bookmarks(dir.path(), &["main".into()], None)
            .unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, "Pushed main to origin");
        assert!(outcome.target_change.is_none());
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "push bookmark main to git remote origin"
        );
        let main = snapshot.bookmarks.iter().find(|b| b.name == "main").unwrap();
        assert_eq!(main.remote.as_deref(), Some("origin"));
        assert_eq!(main.sync, SyncState::Synced);
        let first_commit = node_by_description(&snapshot, "first change").commit_id.clone();
        assert!(bare_branch(bare.path(), "main").unwrap().starts_with(&first_commit));

        // Everything in place records nothing, like the CLI's "Nothing
        // changed."; requested names already matching are just skipped.
        let noop = backend
            .push_bookmarks(dir.path(), &["main".into()], None)
            .unwrap();
        assert!(noop.operation_id.is_none());
        assert_eq!(noop.summary, "Everything is already pushed to origin");

        // Stack two described bookmarks on top; a mixed request pushes
        // only what moved and the op description names exactly that.
        let feature_change = backend.open(dir.path()).unwrap().working_copy;
        backend.describe(dir.path(), &feature_change, "feat: work").unwrap();
        backend.create_bookmark(dir.path(), "feature", &feature_change).unwrap();
        backend.new_change(dir.path(), &feature_change).unwrap();
        let stacked_change = backend.open(dir.path()).unwrap().working_copy;
        backend.describe(dir.path(), &stacked_change, "feat: stacked").unwrap();
        backend.create_bookmark(dir.path(), "stacked", &stacked_change).unwrap();
        backend.new_change(dir.path(), &stacked_change).unwrap();
        let outcome = backend
            .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
            .unwrap();
        assert_eq!(outcome.summary, "Pushed feature to origin");
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "push bookmark feature to git remote origin"
        );

        // Rewriting the stack moves both bookmarks; one call pushes both
        // in one operation, with the CLI's plural op description.
        backend
            .describe(dir.path(), &feature_change, "feat: work, amended")
            .unwrap();
        let outcome = backend
            .push_bookmarks(dir.path(), &["feature".into(), "stacked".into()], None)
            .unwrap();
        assert_eq!(outcome.summary, "Pushed 2 bookmarks to origin");
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "push bookmarks feature, stacked to git remote origin"
        );
        for name in ["feature", "stacked"] {
            let bookmark = snapshot.bookmarks.iter().find(|b| b.name == name).unwrap();
            assert_eq!(bookmark.sync, SyncState::Synced, "{name} synced after push");
            let target_commit = snapshot
                .nodes
                .iter()
                .find(|n| n.id == bookmark.target)
                .unwrap()
                .commit_id
                .clone();
            assert!(
                bare_branch(bare.path(), name).unwrap().starts_with(&target_commit),
                "{name} on the remote where jj says it is"
            );
        }

        // Deleting locally and pushing the name propagates the deletion:
        // the remote branch goes away and the tombstone with it.
        backend.delete_bookmark(dir.path(), "stacked").unwrap();
        let outcome = backend
            .push_bookmarks(dir.path(), &["stacked".into()], None)
            .unwrap();
        assert_eq!(outcome.summary, "Deleted stacked on origin");
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "push bookmark stacked to git remote origin"
        );
        assert!(bare_branch(bare.path(), "stacked").is_none());
        assert!(!snapshot.bookmarks.iter().any(|b| b.name == "stacked"));
    }

    #[test]
    fn push_checks_private_ancestors_before_sending_any_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        let tip = backend.open(root).unwrap().working_copy;
        backend.describe(root, &tip, "public").unwrap();
        backend.create_bookmark(root, "topic", &tip).unwrap();
        let push = || backend.push_bookmarks(root, &["topic".into()], None);
        for config in ["git.private-commits = 'unknown_function()'", "git.private-commits = true"] {
            write_repo_config(root, config);
            assert!(matches!(push(), Err(BackendError::ConfigInvalid(_))));
        }
        write_repo_config(root, "git.private-commits = 'secret()'\n[revset-aliases]\n'secret()' = 'main'");
        let err = push().unwrap_err();
        assert!(err.to_string().contains("it is private"), "{err}");
        assert!(bare_branch(bare.path(), "topic").is_none());
        // Once the ancestor is on this remote it is no longer outgoing.
        write_repo_config(root, "");
        backend.push_bookmarks(root, &["main".into()], None).unwrap();
        write_repo_config(root, "git.private-commits = 'main'");
        push().unwrap();
        assert!(bare_branch(bare.path(), "topic").is_some());
    }

    #[test]
    fn push_refuses_unpresentable_commits_and_bad_requests() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());
        let before = backend.open(dir.path()).unwrap();
        let first_commit = node_by_description(&before, "first change").commit_id.clone();

        // A bookmark on the undescribed working copy refuses with the
        // CLI's wording, recording nothing.
        let wc = before.working_copy.clone();
        backend.create_bookmark(dir.path(), "wip", &wc).unwrap();
        let top_op = backend.open(dir.path()).unwrap().operations[0].id.clone();
        let err = backend
            .push_bookmarks(dir.path(), &["wip".into()], None)
            .unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
        assert!(err.to_string().contains("has no description"), "{err}");
        assert!(bare_branch(bare.path(), "wip").is_none());

        // A conflicted commit refuses the same way.
        backend.describe(dir.path(), &wc, "feat: ours").unwrap();
        std::fs::write(dir.path().join("notes.txt"), "ours\n").unwrap();
        backend.refresh(dir.path()).unwrap();
        backend.new_change(dir.path(), &first).unwrap();
        let theirs = backend.open(dir.path()).unwrap().working_copy;
        std::fs::write(dir.path().join("notes.txt"), "theirs\n").unwrap();
        backend.describe(dir.path(), &theirs, "feat: theirs").unwrap();
        backend.move_change(dir.path(), &theirs, &wc).unwrap();
        backend.create_bookmark(dir.path(), "cbm", &theirs).unwrap();
        let err = backend
            .push_bookmarks(dir.path(), &["cbm".into()], None)
            .unwrap_err();
        assert!(err.to_string().contains("has conflicts"), "{err}");

        // Unknown names refuse (the CLI warns and exits cleanly — from an
        // explicit UI action that is a stale plan); unknown remotes and
        // empty requests refuse too.
        let err = backend
            .push_bookmarks(dir.path(), &["nope".into()], None)
            .unwrap_err();
        assert!(matches!(err, BackendError::BookmarkMissing(_)), "got {err:?}");
        let err = backend
            .push_bookmarks(dir.path(), &["wip".into()], Some("upstream"))
            .unwrap_err();
        assert!(err.to_string().contains("no git remote named"), "{err}");
        let err = backend.push_bookmarks(dir.path(), &[], None).unwrap_err();
        assert!(err.to_string().contains("no bookmarks"), "{err}");

        // A remote branch jj never tracked blocks a same-name local push,
        // like the CLI's "Non-tracking remote bookmark exists". Plain git
        // creates it (and the local remote-tracking ref); the refresh
        // imports it untracked.
        let full_first = git(dir.path(), &["rev-parse", &first_commit]);
        git(
            dir.path(),
            &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/standalone")],
        );
        backend.refresh(dir.path()).unwrap();
        backend.create_bookmark(dir.path(), "standalone", &first).unwrap();
        let err = backend
            .push_bookmarks(dir.path(), &["standalone".into()], None)
            .unwrap_err();
        assert!(err.to_string().contains("non-tracking remote bookmark"), "{err}");

        // A conflicted bookmark refuses before anything runs. The two
        // concurrent moves need *sibling* targets — ancestor/descendant
        // adds fast-forward instead of conflicting.
        backend.new_change(dir.path(), &first).unwrap();
        let sibling = backend.open(dir.path()).unwrap().working_copy;
        let settings = test_settings();
        let workspace = load_workspace(
            &settings,
            dir.path(),
            &default_backend_factories(),
            &default_working_copy_factories(),
        )
        .unwrap();
        let repo = pollster::block_on(workspace.load_at_head()).unwrap();
        let ours_commit = resolve_change_commit(&repo, &wc).unwrap();
        let sibling_commit = resolve_change_commit(&repo, &sibling).unwrap();
        for (commit, op) in [(&ours_commit, "release at ours"), (&sibling_commit, "release at sibling")] {
            let mut tx = repo.start_transaction();
            tx.repo_mut().set_local_bookmark_target(
                RefName::new("release"),
                RefTarget::normal(commit.id().clone()),
            );
            pollster::block_on(tx.commit(op)).unwrap();
        }
        let err = backend
            .push_bookmarks(dir.path(), &["release".into()], None)
            .unwrap_err();
        assert!(err.to_string().contains("is conflicted"), "{err}");

        // None of the refusals recorded a push operation.
        let ops = backend.open(dir.path()).unwrap().operations;
        assert!(
            ops.iter().all(|op| !op.description.starts_with("push bookmark")),
            "refusals recorded nothing"
        );
        let _ = top_op;
    }

    #[test]
    fn push_refuses_when_the_remote_moved_underneath() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());
        let feature_change = backend.open(dir.path()).unwrap().working_copy;
        backend.describe(dir.path(), &feature_change, "feat: work").unwrap();
        backend
            .create_bookmark(dir.path(), "feature", &feature_change)
            .unwrap();
        backend
            .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
            .unwrap();

        // Someone else moves the remote branch (straight in the bare repo,
        // so this workspace has no idea). The next push must not overwrite
        // their move: the force-with-lease expectation fails and nothing
        // records — the CLI's exact posture.
        let first_snapshot = backend.open(dir.path()).unwrap();
        let first_commit_full = bare_branch(bare.path(), "main").unwrap();
        git(bare.path(), &["update-ref", "refs/heads/feature", &first_commit_full]);
        backend
            .describe(dir.path(), &feature_change, "feat: work, amended")
            .unwrap();
        let err = backend
            .push_bookmarks(dir.path(), &["feature".into()], None)
            .unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
        assert!(err.to_string().contains("moved on the remote"), "{err}");
        assert!(err.to_string().contains("fetch"), "{err}");
        let ops = backend.open(dir.path()).unwrap().operations;
        assert!(
            ops[0].description.starts_with("describe commit"),
            "the failed push recorded nothing: {}",
            ops[0].description
        );
        // The remote still holds the other client's position.
        assert_eq!(bare_branch(bare.path(), "feature").unwrap(), first_commit_full);
        let _ = (first, first_snapshot);
    }
    #[test]
    fn fetch_imports_remote_moves_and_prunes() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());

        // Local work published: `feature` on the described change under the
        // working copy, `main` as trunk, both tracked after the push.
        let feature_change = backend.open(dir.path()).unwrap().working_copy;
        backend
            .describe(dir.path(), &feature_change, "feat: local work")
            .unwrap();
        backend
            .create_bookmark(dir.path(), "feature", &feature_change)
            .unwrap();
        backend.new_change(dir.path(), &feature_change).unwrap();
        backend
            .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
            .unwrap();

        // Nothing new on the remote: records nothing, like the CLI's
        // "Nothing changed.".
        let noop = backend.git_fetch(dir.path(), None).unwrap();
        assert!(noop.operation_id.is_none());
        assert_eq!(noop.summary, "Nothing new on origin");

        // Someone lands a commit on the remote's main (straight in the
        // bare repo, so this workspace has no idea). A dirty on-disk edit
        // snapshots first, like every mutation. Fetch imports the move:
        // the tracked local main fast-forwards, and the feature stack now
        // reads behind trunk — "the remote moved under you" made visible.
        std::fs::write(dir.path().join("dirty.txt"), "dirty\n").unwrap();
        let old_main = bare_branch(bare.path(), "main").unwrap();
        let new_main = bare_commit(bare.path(), "main", &old_main, "upstream: lands work");
        let outcome = backend.git_fetch(dir.path(), None).unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, "Fetched 1 bookmark update from origin");
        assert!(outcome.target_change.is_none());
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "fetch from git remote(s) origin"
        );
        assert_eq!(snapshot.operations[1].description, "snapshot working copy");
        let main = snapshot.bookmarks.iter().find(|b| b.name == "main").unwrap();
        assert_eq!(main.sync, SyncState::Synced, "tracked main followed the remote");
        let main_node = snapshot.nodes.iter().find(|n| n.id == main.target).unwrap();
        assert!(new_main.starts_with(&main_node.commit_id));
        let feature_stream = snapshot
            .workstreams
            .iter()
            .find(|w| w.bookmark.as_deref() == Some("feature"))
            .expect("feature stack still a workstream");
        assert_eq!(feature_stream.behind_trunk, 1, "stack reads behind the moved trunk");

        // Deleting a branch on the remote prunes on fetch: the tracked
        // local bookmark follows the deletion, the now-unreachable commit
        // is abandoned (`git.abandon-unreachable-commits`), and its
        // descendant working copy rebases onto the surviving parent.
        git(bare.path(), &["update-ref", "-d", "refs/heads/feature"]);
        let outcome = backend.git_fetch(dir.path(), None).unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, "Fetched 1 bookmark update from origin");
        let snapshot = backend.open(dir.path()).unwrap();
        assert!(
            !snapshot.bookmarks.iter().any(|b| b.name == "feature"),
            "tracked bookmark followed the remote deletion"
        );
        assert!(
            !snapshot
                .nodes
                .iter()
                .any(|n| n.description.starts_with("feat: local work")),
            "unreachable commit abandoned"
        );
        let wc_node = snapshot
            .nodes
            .iter()
            .find(|n| n.id == snapshot.working_copy)
            .unwrap();
        assert_eq!(wc_node.parents, vec![first.clone()], "working copy rebased onto the parent");
    }

    /// trunk ─ lower ─ upper, both bookmarked and pushed, in `root`
    /// with `bare` as origin. Answers the two changes' ids.
    fn pushed_pair(root: &Path, bare: &Path, backend: &JjBackend) -> (String, String) {
        let first = build_colocated_repo(root, backend);
        add_bare_origin(root, bare);
        let (lower, _) = record_change(root, backend, &first, "lower", &[("lower.txt", "l\n")]);
        let (upper, _) = record_change(root, backend, &lower, "upper", &[("upper.txt", "u\n")]);
        backend.create_bookmark(root, "lower", &lower).unwrap();
        backend.create_bookmark(root, "upper", &upper).unwrap();
        let names = ["main".to_owned(), "lower".to_owned(), "upper".to_owned()];
        backend.push_bookmarks(root, &names, None).unwrap();
        (lower, upper)
    }

    /// Someone pushes a branch on top of a published stack: a teammate,
    /// or the same person from another clone. jj calls everything an
    /// untracked remote bookmark contains immutable, so after the fetch
    /// the whole stack is. It is still the user's stack: drawn in the
    /// default view, one workstream, each change marked as held.
    #[test]
    fn a_stack_someone_else_built_on_is_held_not_gone() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);

        let before = backend.open(root).unwrap();
        assert!(before.nodes.iter().all(|n| !n.held));

        // Their branch arrives, on top of `upper`.
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        backend.git_fetch(root, None).unwrap();

        let snapshot = backend.open(root).unwrap();
        for id in [&lower, &upper] {
            let node = snapshot.nodes.iter().find(|n| n.id == *id).expect("still drawn");
            // jj's answer stands: nothing here may rewrite it by hand.
            assert_eq!(node.kind, NodeKind::Immutable, "{id}");
            assert!(node.held, "{id}");
            assert!(!node.is_settled(), "{id}");
        }
        assert!(matches!(
            backend.describe(root, &upper, "edited").unwrap_err(),
            BackendError::ImmutableChange(_)
        ));
        // Their commit is theirs: not drawn here, and not held.
        assert!(!snapshot.nodes.iter().any(|n| n.description == "theirs: on top"));
        // The stack is one workstream still, named by its bookmark.
        let stream = snapshot
            .workstreams
            .iter()
            .find(|ws| ws.node_ids.contains(&upper))
            .expect("the stack is a workstream");
        assert!(stream.node_ids.contains(&lower), "{:?}", stream.node_ids);
        // Trunk is settled history, as ever.
        let trunk = snapshot.nodes.iter().find(|n| n.bookmarks.contains(&"main".to_owned())).unwrap();
        assert!(trunk.is_settled() && !trunk.held);

        // In the Team view their commit is drawn too, as the immutable
        // context it is.
        let team = backend.open_with(root, &SnapshotView::Team).unwrap();
        let theirs = team.nodes.iter().find(|n| n.description == "theirs: on top").unwrap();
        assert!(theirs.is_settled());
        assert!(team.nodes.iter().find(|n| n.id == upper).unwrap().held);
    }

    /// Only a branch that rests on the user's work makes it held. A
    /// teammate's branch the user built on is the other way round: their
    /// commits are below the user's bookmark, and stay plain immutable
    /// history. A second remote branch at the very commit of a local
    /// bookmark holds it like one above.
    #[test]
    fn held_is_for_work_under_someone_elses_branch_not_over_it() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        backend.push_bookmarks(root, &["main".into()], None).unwrap();

        // A teammate's branch on trunk, and the user's change on top of it.
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        bare_commit(bare.path(), "their-base", &main_commit, "theirs: a base");
        backend.git_fetch(root, None).unwrap();
        let team = backend.open_with(root, &SnapshotView::Team).unwrap();
        let base = team.nodes.iter().find(|n| n.description == "theirs: a base").unwrap().id.clone();
        let (mine, _) = record_change(root, &backend, &base, "mine", &[("mine.txt", "m\n")]);
        backend.create_bookmark(root, "mine", &mine).unwrap();
        backend.push_bookmarks(root, &["mine".into()], None).unwrap();

        let snapshot = backend.open(root).unwrap();
        let base_node = snapshot.nodes.iter().find(|n| n.id == base).expect("drawn as the base");
        assert!(base_node.is_settled() && !base_node.held);
        let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
        assert_eq!(mine_node.kind, NodeKind::Mutable);

        // Another branch appears on the remote at the commit `mine` is on.
        let mine_commit = bare_branch(bare.path(), "mine").unwrap();
        git(bare.path(), &["update-ref", "refs/heads/copy-of-mine", &mine_commit]);
        backend.git_fetch(root, None).unwrap();
        let snapshot = backend.open(root).unwrap();
        let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
        assert_eq!(mine_node.kind, NodeKind::Immutable);
        assert!(mine_node.held);
        // The teammate's base under it is still theirs.
        assert!(!snapshot.nodes.iter().find(|n| n.id == base).unwrap().held);
    }

    /// What GitHub's squash merge leaves on the remote: one commit on
    /// main with `commit`'s tree. `commit` must sit directly on main.
    fn bare_squash(bare: &Path, commit: &str, message: &str) -> String {
        let tree = git(bare, &["rev-parse", &format!("{commit}^{{tree}}")]);
        let parent = bare_branch(bare, "main").unwrap();
        let squash = git(
            bare,
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &tree,
                "-p",
                &parent,
                "-m",
                message,
            ],
        );
        git(bare, &["update-ref", "refs/heads/main", &squash]);
        squash
    }

    /// Landing the bottom of a stack while someone else's pull request
    /// sits on its top. The fetch that brings the squash brings their
    /// branch too, and jj then calls what is left of the stack immutable.
    /// It still has to move onto trunk; their commit must not be
    /// rewritten on the way, and no copy of it may appear here.
    #[test]
    fn landing_moves_a_held_stack_and_leaves_someone_elses_commits_alone() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        let squash = bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        assert!(backend.open(root).unwrap().nodes.iter().find(|n| n.id == upper).unwrap().held);

        // A hand edit is refused as before; the landing's rebase is not.
        assert!(matches!(
            backend.rebase_change(root, &upper, &lower).unwrap_err(),
            BackendError::ImmutableChange(_)
        ));
        // Before that rebase, `upper` still sits on the landed commit. It
        // is the user's own, though their branch holds it: the sweep
        // stops for it as for any change of the user's, and does not take
        // it for someone else's commit that may stay behind.
        let err = backend
            .abandon_landed(root, std::slice::from_ref(&lower_commit))
            .unwrap_err();
        assert!(err.to_string().contains("on the landed commits"), "{err}");
        let outcome = backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        assert!(
            outcome.summary.ends_with(
                "; theirs@origin still builds on the commits this replaced and was left as it is"
            ),
            "{}",
            outcome.summary
        );

        let snapshot = backend.open(root).unwrap();
        let moved = snapshot.nodes.iter().find(|n| n.id == upper).unwrap();
        let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
        assert!(squash.starts_with(&parent.commit_id), "upper sits on the squash now");
        // Nothing holds it any more: their branch is on the old commits.
        assert_eq!(moved.kind, NodeKind::Mutable);
        assert!(!moved.held && !moved.is_divergent);
        // Their branch is where it was, on the commit they pushed, and
        // no visible commit here is a copy of theirs.
        assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/theirs"]), theirs);
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(
            !all.nodes.iter().any(|n| n.description == "theirs: on top"),
            "their commit is neither rewritten nor shown"
        );

        // The landed commit is swept although their branch still has it
        // in its history (which is all that makes it immutable now).
        let outcome = backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
        assert!(outcome.summary.starts_with("Abandoned"), "{}", outcome.summary);
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(!all.nodes.iter().any(|n| n.id == lower));
    }

    #[test]
    fn landing_leaves_remote_descendants_beyond_the_graph_limit_on_their_original_commits() {
        let dir = tempfile::tempdir().unwrap();
        let settings = test_settings();
        let (_, repo) =
            pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
        let root = repo.store().root_commit_id().clone();
        let mut tx = repo.start_transaction();
        let lower = write_commit(&mut tx, vec![root.clone()], "lower");
        let upper = write_commit(&mut tx, vec![lower.id().clone()], "upper");
        let trunk = write_commit(&mut tx, vec![root], "squash of lower");
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("upper"), RefTarget::normal(upper.id().clone()));
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(trunk.id().clone()));
        let mut tip = upper.id().clone();
        for n in 0..=MAX_MUTABLE_NODES {
            tip = write_commit(&mut tx, vec![tip], &format!("teammate {n}"))
                .id()
                .clone();
        }
        let remote = RemoteName::new("origin");
        let theirs = RefName::new("theirs").to_remote_symbol(remote);
        for (symbol, target, state) in [
            (RefName::new("main").to_remote_symbol(remote), trunk.id(), RemoteRefState::Tracked),
            (theirs, &tip, RemoteRefState::New),
        ] {
            tx.repo_mut().set_remote_bookmark(
                symbol,
                jj_lib::op_store::RemoteRef {
                    target: RefTarget::normal(target.clone()),
                    state,
                },
            );
        }
        pollster::block_on(tx.commit("fetch a long branch based on upper")).unwrap();

        let backend = test_backend();
        backend
            .rebase_onto_trunk(dir.path(), "origin", "main", &upper.id().hex(), &[lower.id().hex()])
            .unwrap();
        let (workspace, repo) = backend.load_repo_at_head(dir.path()).unwrap();
        let view = repo.view();
        assert_eq!(view.get_remote_bookmark(theirs).target.as_normal(), Some(&tip));
        let moved_id = view.get_local_bookmark(RefName::new("upper")).as_normal().unwrap();
        let moved = repo.store().get_commit(moved_id).unwrap();
        assert_eq!(moved.parent_ids(), std::slice::from_ref(trunk.id()));
        // No rewritten copy of any of the remote-only commits should be visible here.
        let copies = resolve_revset_text(&workspace, repo.as_ref(), r#"description(substring:"teammate")"#)
            .unwrap();
        assert!(pollster::block_on(copies.evaluate(repo.as_ref()).unwrap().is_empty()).unwrap());
    }

    /// Their commit moves only when something of the user's sits on it:
    /// that work cannot stay behind, and it needs what it was built on.
    #[test]
    fn someone_elses_commit_the_user_built_on_moves_with_that_work() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        backend.git_fetch(root, None).unwrap();
        let team = backend.open_with(root, &SnapshotView::Team).unwrap();
        let theirs = team.nodes.iter().find(|n| n.description == "theirs: on top").unwrap().id.clone();
        let (mine, _) = record_change(root, &backend, &theirs, "mine on theirs", &[("m.txt", "m\n")]);
        bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();

        let outcome = backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        assert!(!outcome.summary.contains("left as"), "{}", outcome.summary);
        let snapshot = backend.open(root).unwrap();
        let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
        let below = snapshot.nodes.iter().find(|n| n.id == mine_node.parents[0]).unwrap();
        assert_eq!(below.description, "theirs: on top");
        assert_eq!(below.parents.as_slice(), std::slice::from_ref(&upper));
    }

    /// Their pull request was based on the branch that landed, beside
    /// what is left of the stack. The sweep would abandon the landed
    /// commit under their commit, and jj would rebase theirs onto what
    /// was below it. The landed commit stays instead, as part of their
    /// branch's history, and the sweep says so without failing.
    #[test]
    fn the_sweep_leaves_a_landed_commit_someone_elses_branch_sits_on() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &lower_commit, "theirs: beside upper");
        bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        backend.delete_bookmark(root, "lower").unwrap();

        let outcome = backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
        assert_eq!(outcome.operation_id, None, "nothing was recorded");
        assert!(
            outcome.summary.starts_with(crate::backend::LANDED_LEFT_IN_PLACE)
                && outcome.summary.ends_with("in place: theirs@origin still builds on it"),
            "{}",
            outcome.summary
        );
        // Asked by itself, the same answer: whose branch keeps the landed
        // commit. A commit that is part of trunk rests under none, and
        // neither does an id that names nothing here.
        assert_eq!(
            backend.branches_resting_on(root, std::slice::from_ref(&lower_commit)).unwrap(),
            ["theirs@origin"]
        );
        // Nor does anything rest on a commit of trunk's history, however
        // many branches were made on top of it since.
        let trunk_commit = bare_branch(bare.path(), "main").unwrap();
        bare_commit(bare.path(), "later", &trunk_commit, "later: started on trunk");
        backend.git_fetch(root, None).unwrap();
        assert!(backend.branches_resting_on(root, &[trunk_commit]).unwrap().is_empty());
        assert_eq!(
            backend.branches_resting_on(root, std::slice::from_ref(&lower_commit)).unwrap(),
            ["theirs@origin"]
        );
        assert!(backend
            .branches_resting_on(root, &["0123456789abcdef0123456789abcdef01234567".into()])
            .unwrap()
            .is_empty());
        // Their commit is as they pushed it, on the landed commit.
        assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/theirs"]), theirs);
        let team = backend.open_with(root, &SnapshotView::Team).unwrap();
        let theirs_node = team.nodes.iter().find(|n| n.description == "theirs: beside upper").unwrap();
        assert_eq!(theirs_node.parents.as_slice(), std::slice::from_ref(&lower));

        // A change of the user's own on a landed commit still stops the
        // sweep, as before: that one would lose what landed.
        let (_late, _) = record_change(root, &backend, &lower, "late", &[("late.txt", "x\n")]);
        let err = backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap_err();
        assert!(err.to_string().contains("on the landed commits"), "{err}");
    }

    /// A commit made on the remote by someone else: `parent`'s tree with
    /// `file` set to `text`, on `branch`. Returns the full commit hex.
    fn bare_file_commit(
        bare: &Path,
        branch: &str,
        parent: &str,
        message: &str,
        file: &str,
        text: &str,
    ) -> String {
        let piped = |args: &[&str], input: &str| -> String {
            use std::io::Write as _;
            let mut child = std::process::Command::new("git")
                .arg("-C")
                .arg(bare)
                .args(args)
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .expect("git binary available");
            child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "git {args:?}");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let blob = piped(&["hash-object", "-w", "--stdin"], text);
        let mut entries: Vec<String> = git(bare, &["ls-tree", parent])
            .lines()
            .filter(|line| !line.ends_with(&format!("\t{file}")))
            .map(str::to_owned)
            .collect();
        entries.push(format!("100644 blob {blob}\t{file}"));
        let tree = piped(&["mktree"], &(entries.join("\n") + "\n"));
        let commit = git(
            bare,
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                message,
            ],
        );
        git(bare, &["update-ref", &format!("refs/heads/{branch}"), &commit]);
        commit
    }

    /// The user rewrote a change after someone else had built on it. The
    /// fetch that brings their branch brings the old commit back into
    /// view: the change now has two commits, and the old one is not the
    /// user's to abandon. The snapshot says which kind of divergence
    /// this is, and a landing's rebase goes on with the user's commit and
    /// leaves their branch, and the old commit it keeps, where they are.
    #[test]
    fn an_old_copy_someone_elses_branch_keeps_is_not_the_users_divergence() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let old_upper = bare_branch(bare.path(), "upper").unwrap();
        // They build on `upper` as it is. The user amends it before
        // fetching, and publishes the amended one.
        let theirs = bare_file_commit(
            bare.path(),
            "theirs",
            &old_upper,
            "theirs: on top",
            "theirs.txt",
            "t\n",
        );
        backend.describe(root, &upper, "upper, amended").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();

        let amended = |snapshot: &RepoSnapshot| {
            snapshot
                .nodes
                .iter()
                .find(|n| n.description == "upper, amended")
                .cloned()
                .expect("the amended change is drawn")
        };
        let snapshot = backend.open(root).unwrap();
        let node = amended(&snapshot);
        // Two commits of one change, and the other is theirs to keep.
        assert!(node.is_divergent && node.old_copies_held && !node.diverged_here());
        assert_eq!(node.kind, NodeKind::Mutable);
        assert!(snapshot.nodes.iter().find(|n| n.id == lower).unwrap().held);
        // Their branch rests on the commit it was built on, and on that
        // one only: the amended commit is not in its history.
        let new_upper = bare_branch(bare.path(), "upper").unwrap();
        assert_ne!(new_upper, old_upper);
        assert_eq!(
            backend.branches_resting_on(root, std::slice::from_ref(&old_upper)).unwrap(),
            ["theirs@origin"]
        );
        assert!(backend
            .branches_resting_on(root, std::slice::from_ref(&new_upper))
            .unwrap()
            .is_empty());

        // `lower` lands and what is left moves onto trunk. Nothing here
        // pushes to their branch: it stays where its author left it, the
        // change still has two commits here, and ending that is still
        // theirs to do (by rebasing their branch, or deleting it).
        bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        let landed = std::slice::from_ref(&lower_commit);
        backend.rebase_onto_trunk(root, "origin", "main", &node.id, landed).unwrap();
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
        let snapshot = backend.open(root).unwrap();
        let node = amended(&snapshot);
        assert!(node.is_divergent && node.old_copies_held && !node.diverged_here());
        assert_eq!(node.kind, NodeKind::Mutable);
    }

    /// A commit can be immutable twice over: someone else's branch rests
    /// on it, and it carries a tag. Leaving their branch out of the
    /// reckoning must leave the tag standing: the change is settled, not
    /// held, and a landing rewrites nothing under it. What is immutable
    /// on account of their branch alone, above the tag, is still held.
    /// (Found in review: a tagged change with someone's branch at the
    /// same commit read as held, and the landing's rebase rewrote it.)
    #[test]
    fn a_tag_keeps_a_change_settled_whoever_else_rests_on_it() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let (top, _) = record_change(root, &backend, &upper, "top", &[("top.txt", "t\n")]);
        backend.create_bookmark(root, "top", &top).unwrap();
        backend.push_bookmarks(root, &["top".into()], None).unwrap();
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let top_commit = bare_branch(bare.path(), "top").unwrap();
        // On the remote: a tag on `upper`, someone's branch at that very
        // commit, and another at `top`'s.
        git(bare.path(), &["tag", "v1", &upper_commit]);
        git(bare.path(), &["update-ref", "refs/heads/copy-of-upper", &upper_commit]);
        git(bare.path(), &["update-ref", "refs/heads/copy-of-top", &top_commit]);
        backend.git_fetch(root, None).unwrap();

        let snapshot = backend.open(root).unwrap();
        let node = |id: &str| snapshot.nodes.iter().find(|n| n.id == id).cloned();
        let team = backend.open_with(root, &SnapshotView::Team).unwrap();
        for id in [&lower, &upper] {
            // Settled history is not drawn with the user's own changes.
            let found = node(id).or_else(|| team.nodes.iter().find(|n| n.id == *id).cloned());
            let found = found.expect("the tagged change is in view somewhere");
            assert_eq!(found.kind, NodeKind::Immutable, "{id}");
            assert!(!found.held && found.is_settled(), "{id}");
        }
        let top_node = node(&top).expect("the change above the tag is still the user's");
        assert!(top_node.held && !top_node.is_settled());

        // The landing's two mutations refuse the tagged changes.
        assert!(matches!(
            backend
                .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
                .unwrap_err(),
            BackendError::ImmutableChange(_)
        ));
        assert!(matches!(
            backend.abandon_landed(root, std::slice::from_ref(&upper_commit)).unwrap_err(),
            BackendError::ImmutableChange(_)
        ));
        // Nothing was rewritten: the tag and the branch are where they were.
        assert_eq!(bare_branch(bare.path(), "upper").unwrap(), upper_commit);
        let after = backend.open_with(root, &SnapshotView::Team).unwrap();
        let upper_after = after.nodes.iter().find(|n| n.id == upper).unwrap();
        assert!(upper_commit.starts_with(&upper_after.commit_id));
    }

    /// The same for whatever the user's own `immutable_heads()` names: a
    /// change it makes immutable stays settled when someone else's branch
    /// also rests on it. And a configuration that names every remote
    /// branch some other way than jj's `untracked_remote_bookmarks()`
    /// cannot be taken apart: under it nothing is held.
    #[test]
    fn what_the_users_immutable_heads_names_for_its_own_reasons_stays_settled() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        backend.git_fetch(root, None).unwrap();
        let held = |id: &str| {
            let snapshot = backend.open_with(root, &SnapshotView::Team).unwrap();
            snapshot.nodes.iter().find(|n| n.id == id).map(|n| n.held)
        };
        // jj's default: both are held by their branch.
        assert_eq!((held(&lower), held(&upper)), (Some(true), Some(true)));

        // The user's configuration protects `lower` as well.
        write_repo_config(
            root,
            "[revset-aliases]\n'immutable_heads()' = \
             'builtin_immutable_heads() | bookmarks(exact:\"lower\")'\n",
        );
        assert_eq!((held(&lower), held(&upper)), (Some(false), Some(true)));

        // Every remote branch, by another name: their branch cannot be
        // told from the user's reasons, and stays one of them.
        write_repo_config(
            root,
            "[revset-aliases]\n'immutable_heads()' = \
             'present(trunk()) | tags() | remote_bookmarks()'\n",
        );
        assert_eq!((held(&lower), held(&upper)), (Some(false), Some(false)));
    }

    /// A configuration can call jj's `untracked_remote_bookmarks` with an
    /// argument: a remote, a name pattern. An alias cannot stand in for a
    /// call with arguments, so their branches cannot be set aside in such
    /// an `immutable_heads()`. Then nothing is taken apart: everything it
    /// names is settled, nothing is held, and the repository opens as it
    /// does for jj. (Found in review: once someone's branch had been
    /// fetched onto a stack, every snapshot failed with a configuration
    /// error.)
    #[test]
    fn untracked_remote_bookmarks_called_with_an_argument_leaves_everything_settled() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        backend.git_fetch(root, None).unwrap();

        for call in [
            "untracked_remote_bookmarks(remote=\"origin\")",
            "untracked_remote_bookmarks(\"theirs\")",
        ] {
            write_repo_config(
                root,
                &format!(
                    "[revset-aliases]\n'immutable_heads()' = 'present(trunk()) | tags() | {call}'\n"
                ),
            );
            // Both views open, and the stack under their branch reads as
            // it does for jj: immutable, and not held.
            backend.open(root).unwrap_or_else(|err| panic!("{call}: {err}"));
            let team = backend
                .open_with(root, &SnapshotView::Team)
                .unwrap_or_else(|err| panic!("{call}: {err}"));
            for id in [&lower, &upper] {
                let node = team.nodes.iter().find(|n| n.id == *id).expect("in view");
                assert_eq!(node.kind, NodeKind::Immutable, "{call}: {id}");
                assert!(!node.held && node.is_settled(), "{call}: {id}");
            }
            // The landing's two mutations rewrite nothing under it.
            assert!(
                matches!(
                    backend
                        .rebase_onto_trunk(
                            root,
                            "origin",
                            "main",
                            &upper,
                            std::slice::from_ref(&lower_commit)
                        )
                        .unwrap_err(),
                    BackendError::ImmutableChange(_)
                ),
                "{call}"
            );
            assert!(
                matches!(
                    backend.abandon_landed(root, std::slice::from_ref(&upper_commit)).unwrap_err(),
                    BackendError::ImmutableChange(_)
                ),
                "{call}"
            );
        }
    }

    /// `untracked_remote_bookmarks()` can be an alias of the user's own,
    /// standing in for jj's function. What it names is then the user's
    /// reason like any other, and it is not set aside: a change it makes
    /// immutable is settled, with or without someone's branch on it, and
    /// a landing rewrites nothing under it. (Found in review: the user's
    /// helper was replaced whole, the change read as held, and the
    /// landing's rebase was let through.)
    #[test]
    fn a_helper_of_the_users_own_named_untracked_remote_bookmarks_is_not_set_aside() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        write_repo_config(
            root,
            "[revset-aliases]\n'untracked_remote_bookmarks()' = 'bookmarks(exact:\"upper\")'\n",
        );
        let settled = |when: &str| {
            let team = backend.open_with(root, &SnapshotView::Team).unwrap();
            for id in [&lower, &upper] {
                let node = team.nodes.iter().find(|n| n.id == *id).expect("in view");
                assert_eq!(node.kind, NodeKind::Immutable, "{when}: {id}");
                assert!(!node.held && node.is_settled(), "{when}: {id}");
            }
        };
        settled("before anyone else's branch");
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        backend.git_fetch(root, None).unwrap();
        settled("with their branch on it");

        assert!(matches!(
            backend
                .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
                .unwrap_err(),
            BackendError::ImmutableChange(_)
        ));
        assert!(matches!(
            backend.abandon_landed(root, std::slice::from_ref(&upper_commit)).unwrap_err(),
            BackendError::ImmutableChange(_)
        ));
    }

    /// Take `name@origin` over for pull request `number`, which is based
    /// on `base`, with nothing said about where GitHub has its head.
    fn take_over(
        backend: &JjBackend,
        root: &Path,
        name: &str,
        number: u64,
        author: Option<&str>,
        base: &str,
    ) -> Result<MutationOutcome, BackendError> {
        backend.take_over_branch(
            root,
            &TakeOverRequest {
                bookmark: name,
                remote: "origin",
                number,
                author,
                base,
                head: None,
            },
        )
    }

    /// A commit in a bare repository that adds or replaces `files` on top
    /// of `parent`, as someone else would push it; `branch` is pointed at
    /// it. Lines of `headers` go into the commit as they are (a
    /// `change-id` for one, which is how jj tells a change it made).
    fn bare_change(
        bare: &Path,
        branch: &str,
        parent: &str,
        message: &str,
        files: &[(&str, &str)],
        headers: &[&str],
    ) -> String {
        use std::io::Write as _;
        let index = tempfile::NamedTempFile::new().unwrap();
        let run = |args: &[&str], input: Option<&str>| -> String {
            let mut child = std::process::Command::new("git")
                .arg("-C")
                .arg(bare)
                .args(args)
                .env("GIT_INDEX_FILE", index.path())
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.unwrap_or_default().as_bytes())
                .unwrap();
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        std::fs::remove_file(index.path()).unwrap();
        run(&["read-tree", &format!("{parent}^{{tree}}")], None);
        for (path, text) in files {
            let blob = run(&["hash-object", "-w", "--stdin"], Some(text));
            run(
                &["update-index", "--add", "--cacheinfo", &format!("100644,{blob},{path}")],
                None,
            );
        }
        let tree = run(&["write-tree"], None);
        let who = "Upstream <upstream@example.com> 1700000000 +0000";
        let mut object = format!("tree {tree}\nparent {parent}\nauthor {who}\ncommitter {who}\n");
        for header in headers {
            object.push_str(header);
            object.push('\n');
        }
        object.push_str(&format!("\n{message}\n"));
        let commit = run(&["hash-object", "-t", "commit", "-w", "--stdin"], Some(&object));
        git(bare, &["update-ref", &format!("refs/heads/{branch}"), &commit]);
        commit
    }

    /// Someone opened a pull request on the stack, and it is taken over.
    /// Their branch becomes a bookmark here at what the remote has, the
    /// repository records for which pull request and whose, and nothing
    /// is pushed. The changes under their branch, held until then, are
    /// the user's to rewrite again: no branch of someone else's rests on
    /// them any more.
    #[test]
    fn taking_over_a_branch_makes_it_a_bookmark_here_and_records_whose_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
        backend.git_fetch(root, None).unwrap();
        let before = backend.open(root).unwrap();
        assert!(before.taken_over.is_empty());
        assert!(before.nodes.iter().find(|n| n.id == upper).unwrap().held);
        assert!(before.bookmarks.iter().any(|b| b.name == "theirs" && !b.is_local && !b.tracked));

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!(
                "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, at {}, and nothing \
                 was pushed",
                &theirs[..8]
            )
        );
        let after = backend.open(root).unwrap();
        assert_eq!(
            after.operations[0].description,
            "take over theirs@origin (pull request #9)"
        );
        assert_eq!(
            after.taken_over,
            [TakenOver {
                bookmark: "theirs".into(),
                remote: "origin".into(),
                number: 9,
                author: Some("kim".into()),
            }]
        );
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs").unwrap();
        assert!(bookmark.is_local && bookmark.tracked);
        assert_eq!(bookmark.sync, SyncState::Synced);
        // Theirs is a change like any other here, and what was held under
        // it is not held any more.
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.kind, NodeKind::Mutable);
        assert!(theirs.starts_with(&their_node.commit_id));
        let upper_node = after.nodes.iter().find(|n| n.id == upper).unwrap();
        assert_eq!(upper_node.kind, NodeKind::Mutable);
        assert!(!upper_node.held);
        // Nothing was pushed: the branch is where they left it.
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);

        // Taken already.
        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap_err();
        assert!(err.to_string().contains("is a bookmark here already"), "{err}");
        // A name that another bookmark here has is not their branch.
        bare_commit(bare.path(), "clash", &upper_commit, "theirs: another one");
        backend.create_bookmark(root, "clash", &upper).unwrap();
        backend.git_fetch(root, None).unwrap();
        let err = take_over(&backend, root, "clash", 10, None, "upper")
            .unwrap_err();
        assert!(
            err.to_string().contains("exists here and is not that branch"),
            "{err}"
        );
        // And one that is not on the remote at all.
        let err = take_over(&backend, root, "nowhere", 11, None, "upper")
            .unwrap_err();
        assert!(err.to_string().contains("there is no remote bookmark nowhere@origin"), "{err}");
    }

    /// From the take-over on, Jiji pushes to a branch someone else made.
    /// Every such push carries what the last fetch saw as its lease: a
    /// commit they pushed since is never overwritten, and the push says
    /// that the branch moved.
    #[test]
    fn a_push_of_a_taken_over_branch_never_overwrites_what_they_pushed_since() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
        backend.git_fetch(root, None).unwrap();
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        // Their change is amended here...
        let snapshot = backend.open(root).unwrap();
        let change = snapshot
            .nodes
            .iter()
            .find(|n| n.description == "theirs: a helping change")
            .unwrap()
            .id
            .clone();
        backend.describe(root, &change, "theirs: a helping change, finished").unwrap();
        // ...and they push once more, which this repository has not seen.
        let again = bare_commit(bare.path(), "theirs", &theirs, "theirs: one more");

        let err = backend
            .push_bookmarks(root, &["theirs".into()], None)
            .unwrap_err();
        assert!(
            err.to_string().contains("theirs moved on the remote since the last fetch"),
            "{err}"
        );
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), again);

        // With nothing of theirs in between, the same push goes through,
        // and the commit keeps its author.
        git(bare.path(), &["update-ref", "refs/heads/theirs", &theirs]);
        backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
        let pushed = bare_branch(bare.path(), "theirs").unwrap();
        assert_ne!(pushed, theirs);
        assert_eq!(
            git(bare.path(), &["log", "-1", "--format=%an", &pushed]),
            git(bare.path(), &["log", "-1", "--format=%an", &theirs])
        );
    }

    /// Giving a branch back is the reverse of taking it over: it is no
    /// bookmark here any more, the remote branch is not touched, and the
    /// changes under it are held again. It is refused where it would
    /// leave something behind: changes here that were never published, or
    /// work of the user's own that sits on the branch.
    #[test]
    fn giving_a_branch_back_is_the_reverse_and_strands_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
        backend.git_fetch(root, None).unwrap();

        // Only what was taken over can be given back.
        let err = backend.give_back_branch(root, "upper", "origin", 9).unwrap_err();
        assert!(err.to_string().contains("was not taken over here"), "{err}");

        take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        // Still only that: a bookmark of the user's own is not given back
        // because another branch was taken over.
        let err = backend.give_back_branch(root, "upper", "origin", 9).unwrap_err();
        assert!(err.to_string().contains("was not taken over here"), "{err}");
        let outcome = backend.give_back_branch(root, "theirs", "origin", 9).unwrap();
        assert_eq!(
            outcome.summary,
            "Gave back \u{201c}theirs\u{201d}: it is no bookmark here any more, and \
             theirs@origin is as it was"
        );
        let after = backend.open(root).unwrap();
        assert_eq!(
            after.operations[0].description,
            "give back theirs@origin (pull request #9)"
        );
        assert!(after.taken_over.is_empty());
        assert!(after.bookmarks.iter().any(|b| b.name == "theirs" && !b.is_local && !b.tracked));
        assert!(!after.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local));
        assert!(after.nodes.iter().find(|n| n.id == upper).unwrap().held);
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
        // And a push of it from here is no longer possible at all.
        assert!(backend.push_bookmarks(root, &["theirs".into()], None).is_err());

        // Taken over again, and changed here without publishing.
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        let snapshot = backend.open(root).unwrap();
        let change = snapshot
            .nodes
            .iter()
            .find(|n| n.description == "theirs: a helping change")
            .unwrap()
            .id
            .clone();
        backend.describe(root, &change, "theirs: a helping change, finished").unwrap();
        let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
        assert!(
            err.to_string().contains("is not what origin has for it") && err.to_string().contains("Publish it"),
            "{err}"
        );
        // Published, it can go back. Unless work of the user's sits on it.
        backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
        let (mine, _) = record_change(root, &backend, &change, "mine: on theirs", &[("m.txt", "m\n")]);
        backend.create_bookmark(root, "mine", &mine).unwrap();
        let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
        assert!(
            err.to_string().contains("\u{201c}mine\u{201d} of yours sits on \u{201c}theirs\u{201d}"),
            "{err}"
        );
        assert_eq!(backend.open(root).unwrap().taken_over.len(), 1, "refused: still taken over");
        // Without its bookmark that change is still work of the user's.
        backend.delete_bookmark(root, "mine").unwrap();
        let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
        assert!(
            err.to_string().contains(&format!("{mine} of yours sits on \u{201c}theirs\u{201d}")),
            "{err}"
        );
        // Gone, what is left on the branch is a working copy with nothing
        // in it, and that is no work to strand.
        backend.abandon_change(root, &mine).unwrap();
        backend.give_back_branch(root, "theirs", "origin", 9).unwrap();
        assert!(backend.open(root).unwrap().taken_over.is_empty());
        // Given back, the record has forgotten it: tracked by hand
        // afterwards, the branch is a bookmark like any other of the
        // user's, and nothing says it was taken over.
        backend.track_bookmark(root, "theirs", "origin").unwrap();
        let by_hand = backend.open(root).unwrap();
        assert!(by_hand.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local && b.tracked));
        assert!(by_hand.taken_over.is_empty());
    }

    /// The record is not what a snapshot stands on. A record that cannot
    /// be read shows nothing and the repository still opens; an entry
    /// whose bookmark no longer tracks its branch is left over and is not
    /// shown. The command that would change the record says what is wrong.
    #[test]
    fn the_record_of_taken_over_branches_never_stops_a_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
        backend.git_fetch(root, None).unwrap();
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);

        // Untracked by hand: the entry is left over.
        backend.untrack_bookmark(root, "theirs", "origin").unwrap();
        assert!(backend.open(root).unwrap().taken_over.is_empty());

        // Not a record at all.
        let record = root.join(".jj/repo/jiji/taken-over.json");
        assert!(record.exists());
        std::fs::write(&record, "not json").unwrap();
        assert!(backend.open(root).unwrap().taken_over.is_empty());
        bare_commit(bare.path(), "more", &upper_commit, "theirs: another");
        backend.git_fetch(root, None).unwrap();
        let err = take_over(&backend, root, "more", 10, None, "upper")
            .unwrap_err();
        assert!(err.to_string().contains("taken-over.json"), "{err}");
        assert!(!backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "more" && b.is_local));
    }

    /// Their branch was built on `upper` as it was then, and the user has
    /// rewritten `upper` since: the branch carries the earlier copy. Taken
    /// over as it is, that copy would sit under a bookmark here beside
    /// the current one, the same change twice. So the take-over brings
    /// their change onto the copy the user has now, here only, and says
    /// so; the push that follows is an ordinary one, under the lease.
    #[test]
    fn taking_over_a_branch_built_on_an_earlier_copy_brings_it_onto_the_current_one() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let earlier = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &earlier, "theirs: a helping change");
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!(
                "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was \
                 pushed. It was built on an earlier copy of {upper}, so its one change was \
                 rebased onto \u{201c}upper\u{201d} as it is here, here only; the next Publish \
                 pushes that"
            )
        );
        let after = backend.open(root).unwrap();
        // One copy of every change: nothing is divergent, and theirs sits
        // on `upper` as it is now.
        assert!(
            after.nodes.iter().all(|n| !n.is_divergent),
            "{:?}",
            after.nodes.iter().map(|n| (&n.id, n.is_divergent)).collect::<Vec<_>>()
        );
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        assert!(bookmark.tracked);
        assert_ne!(bookmark.sync, SyncState::Synced);
        assert_eq!(outcome.target_change.as_deref(), Some(bookmark.target.as_str()));
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
        assert_eq!(their_node.kind, NodeKind::Mutable);
        assert_eq!(their_node.description, "theirs: a helping change");
        assert_eq!(after.taken_over.len(), 1);
        // Nothing was pushed: the branch is where they left it.
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
        // Unpublished, the rebase is a change here that giving back would
        // strand.
        let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
        assert!(err.to_string().contains("is not what origin has for it"), "{err}");

        // The publish that follows: their commit, on the user's current
        // one, with its author kept.
        backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
        let pushed = bare_branch(bare.path(), "theirs").unwrap();
        assert_ne!(pushed, theirs);
        assert_eq!(
            git(bare.path(), &["rev-parse", &format!("{pushed}^")]),
            bare_branch(bare.path(), "upper").unwrap()
        );
        assert_eq!(git(bare.path(), &["log", "-1", "--format=%an", &pushed]), "Upstream");

        // A branch that is at the earlier copy and has nothing of its own
        // is not taken over, and nothing is left behind.
        git(bare.path(), &["update-ref", "refs/heads/copycat", &earlier]);
        backend.git_fetch(root, None).unwrap();
        let err = take_over(&backend, root, "copycat", 10, None, "upper")
            .unwrap_err();
        assert!(
            err.to_string().contains("with nothing of its own on top: there is nothing to take over"),
            "{err}"
        );
        // Nor is one that is at a commit `upper` has: there is nothing in
        // it that is not the user's already.
        let current = bare_branch(bare.path(), "upper").unwrap();
        git(bare.path(), &["update-ref", "refs/heads/same", &current]);
        backend.git_fetch(root, None).unwrap();
        let err = take_over(&backend, root, "same", 12, None, "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not apply the change: same@origin has nothing that is not in \
             \u{201c}upper\u{201d} already: there is nothing to take over"
        );
        // Nor is one whose own change does not sit on the earlier copy in
        // one line (here a merge of it with another commit): there is no
        // one place to bring it to.
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let tree = git(bare.path(), &["rev-parse", &format!("{earlier}^{{tree}}")]);
        let knot = git(
            bare.path(),
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &tree,
                "-p",
                &earlier,
                "-p",
                &lower_commit,
                "-m",
                "theirs: a merge",
            ],
        );
        git(bare.path(), &["update-ref", "refs/heads/knot", &knot]);
        backend.git_fetch(root, None).unwrap();
        let err = take_over(&backend, root, "knot", 11, None, "upper")
            .unwrap_err();
        assert!(
            err.to_string().contains("is a merge: there is no one place to bring its changes to"),
            "{err}"
        );
        let after = backend.open(root).unwrap();
        assert!(!after
            .bookmarks
            .iter()
            .any(|b| ["copycat", "knot", "same"].contains(&b.name.as_str()) && b.is_local));
        assert_eq!(after.taken_over.len(), 1);
    }

    /// The same after a landing. The branch under theirs landed by squash,
    /// and the landing rebased the rest of the stack onto trunk, leaving
    /// their branch on the commits it replaced and out of view here. Taken
    /// over then, their change comes onto `upper` as it is now, and the
    /// landed commit and the earlier copy stay out of view.
    #[test]
    fn taking_over_after_the_branch_under_it_landed_brings_theirs_onto_the_stack() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        // The landing of `lower`, as Land runs it.
        let squash = bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.delete_bookmark(root, "lower").unwrap();
        backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
        let before = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(!before.nodes.iter().any(|n| n.description == "theirs: on top"));

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        assert!(
            outcome.summary.contains(&format!(
                "It was built on an earlier copy of {upper}, so its one change was rebased onto \
                 \u{201c}upper\u{201d} as it is here, here only"
            )),
            "{}",
            outcome.summary
        );
        let after = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.description, "theirs: on top");
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
        // `upper` sits on the squash, and the landed commit is not back.
        let upper_node = after.nodes.iter().find(|n| n.id == upper).unwrap();
        let on = after.nodes.iter().find(|n| n.id == upper_node.parents[0]).unwrap();
        assert!(squash.starts_with(&on.commit_id));
        assert!(!after.nodes.iter().any(|n| n.id == lower));
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
    }

    /// Their branch carries a copy of the user's change that was not made
    /// here: someone rewrote it elsewhere. That is a second version of the
    /// change, not an earlier one, and a take-over does not choose between
    /// the two: it is refused, and nothing changes.
    #[test]
    fn a_branch_with_another_version_of_the_users_change_is_not_taken_over() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        // The same commit with other words: jj keeps a change's id in the
        // commit's header, so this is that change, rewritten elsewhere.
        let object = std::process::Command::new("git")
            .arg("-C")
            .arg(bare.path())
            .args(["cat-file", "commit", &upper_commit])
            .output()
            .unwrap();
        let object = String::from_utf8(object.stdout).unwrap();
        assert!(object.contains("\nchange-id "), "{object}");
        let mut write = std::process::Command::new("git")
            .arg("-C")
            .arg(bare.path())
            .args(["hash-object", "-t", "commit", "-w", "--stdin"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        write
            .stdin
            .take()
            .unwrap()
            .write_all(object.replace("upper", "upper, as someone else has it").as_bytes())
            .unwrap();
        let elsewhere = String::from_utf8(write.wait_with_output().unwrap().stdout)
            .unwrap()
            .trim()
            .to_owned();
        assert_ne!(elsewhere, upper_commit);
        bare_commit(bare.path(), "theirs", &elsewhere, "theirs: on their version");
        backend.git_fetch(root, None).unwrap();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin carries a copy of {upper} that is not \
                 an earlier copy of the one here: there are two versions of that change, and \
                 which one stands is yours to decide. Nothing was changed"
            )
        );
        let after = backend.open(root).unwrap();
        assert!(after.taken_over.is_empty());
        assert!(!after.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local));
    }

    /// A landing under their branch leaves their commits out of view
    /// here. Where nothing of the user's has a current copy under them
    /// (here the user dropped the change they were built on), there is
    /// nowhere to bring them to. Taken over, they are in view again all
    /// the same, on the commits they were pushed on: a bookmark brings
    /// what it points at into view, and the take-over relies on that.
    #[test]
    fn a_take_over_brings_their_commits_back_into_view() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        backend.delete_bookmark(root, "upper").unwrap();
        backend.abandon_change(root, &upper).unwrap();
        let before = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(!before.nodes.iter().any(|n| n.description == "theirs: on top"));

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "main")
            .unwrap();
        assert!(
            outcome.summary.ends_with(&format!("at {}, and nothing was pushed", &theirs[..8])),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        assert_eq!(bookmark.sync, SyncState::Synced);
        let their_node = after
            .nodes
            .iter()
            .find(|n| n.id == bookmark.target)
            .expect("their change is drawn");
        assert_eq!(their_node.kind, NodeKind::Mutable);
        assert_eq!(their_node.description, "theirs: on top");
    }

    /// The record is about a branch on its remote. Untracking the bookmark
    /// here leaves the branch theirs, and tracking it again takes it up
    /// again. Once the branch is gone from the remote, deleted from here
    /// or found deleted by a fetch, the record forgets it: a branch of
    /// that name made later is the user's own.
    #[test]
    fn the_record_forgets_a_branch_once_it_is_gone_from_its_remote() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
        bare_commit(bare.path(), "more", &upper_commit, "theirs: another");
        backend.git_fetch(root, None).unwrap();
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
            .unwrap();
        take_over(&backend, root, "more", 10, Some("sam"), "upper")
            .unwrap();
        let taken = |backend: &JjBackend| -> Vec<u64> {
            backend.open(root).unwrap().taken_over.iter().map(|t| t.number).collect()
        };
        let recorded = || -> String {
            std::fs::read_to_string(root.join(".jj/repo/jiji/taken-over.json")).unwrap()
        };
        assert_eq!(taken(&backend), [9, 10]);

        // Untracked here: nothing to show, and the branch is still
        // theirs. A fetch in between changes nothing of that. Tracked
        // again, it is the taken-over branch it was.
        backend.untrack_bookmark(root, "theirs", "origin").unwrap();
        bare_commit(bare.path(), "unrelated", &upper_commit, "theirs: something else");
        backend.git_fetch(root, None).unwrap();
        assert_eq!(taken(&backend), [10]);
        assert!(recorded().contains("\"theirs\""), "{}", recorded());
        backend.track_bookmark(root, "theirs", "origin").unwrap();
        assert_eq!(taken(&backend), [9, 10]);

        // Deleted on the remote from here: its life is over.
        backend.delete_remote_bookmark(root, "theirs", "origin").unwrap();
        assert_eq!(bare_branch(bare.path(), "theirs"), None);
        assert!(!recorded().contains("\"theirs\""), "{}", recorded());
        // A branch of the user's own with that name, pushed and tracked,
        // is the user's own.
        backend.create_bookmark(root, "theirs", &upper).unwrap();
        backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
        let again = backend.open(root).unwrap();
        assert!(again.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local && b.tracked));
        assert_eq!(taken(&backend), [10]);

        // Deleted on the remote by someone else, and found so by a fetch.
        git(bare.path(), &["update-ref", "-d", "refs/heads/more"]);
        backend.git_fetch(root, None).unwrap();
        assert!(!recorded().contains("\"more\""), "{}", recorded());
        assert!(taken(&backend).is_empty());
    }

    /// The stale pull request the tests below start from: `theirs` (#9)
    /// was pushed on `upper`, and the user reworded `upper` afterwards
    /// and pushed that. Answers the user's `upper`, the commit `upper`
    /// was when they built on it, and their commit.
    fn stale_theirs(root: &Path, bare: &Path, backend: &JjBackend) -> (String, String, String) {
        let (_lower, upper) = pushed_pair(root, bare, backend);
        let earlier = bare_branch(bare, "upper").unwrap();
        let theirs = bare_change(
            bare,
            "theirs",
            &earlier,
            "theirs: a helping change",
            &[("help.txt", "h\n")],
            &[],
        );
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();
        (upper, earlier, theirs)
    }

    /// What a refused take-over leaves: no bookmark, no record, and no
    /// operation.
    fn assert_nothing_was_taken(root: &Path, backend: &JjBackend, name: &str, last: &str) {
        let after = backend.open(root).unwrap();
        assert!(!after.bookmarks.iter().any(|b| b.name == name && b.is_local));
        assert!(after.bookmarks.iter().any(|b| b.name == name && !b.is_local && !b.tracked));
        assert!(after.taken_over.is_empty());
        assert!(!root.join(".jj/repo/jiji/taken-over.json").exists());
        assert_eq!(after.operations[0].id, last, "{}", after.operations[0].description);
    }

    /// Kim's #10 is built on kim's #9, and #9 is stale. Taking #9 over
    /// rebases #9's change and nothing else: #10's commit is not this
    /// take-over's, so it gets no copy here and its branch stays on the
    /// commit it was pushed on. Taken over afterwards, #10 comes onto #9
    /// as that is here.
    #[test]
    fn a_take_over_leaves_another_branch_built_on_theirs_exactly_as_it_is() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let earlier = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_change(
            bare.path(),
            "theirs",
            &earlier,
            "theirs: a helping change",
            &[("help.txt", "h\n")],
            &[],
        );
        let next =
            bare_change(bare.path(), "next", &theirs, "next: on theirs", &[("next.txt", "n\n")], &[]);
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.ends_with(
                "the next Publish pushes that. next@origin still builds on the commits this \
                 replaced, and was left as it is"
            ),
            "{}",
            outcome.summary
        );
        let after = backend.open_with(root, &SnapshotView::All).unwrap();
        // No copy of #10's change was made here, and its branch is on the
        // commit it was pushed on.
        assert!(
            !after
                .nodes
                .iter()
                .any(|n| n.description == "next: on theirs" && n.kind == NodeKind::Mutable),
            "{:?}",
            after.nodes.iter().map(|n| (&n.description, &n.kind)).collect::<Vec<_>>()
        );
        assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/next"]), next);
        assert!(after.bookmarks.iter().any(|b| b.name == "next" && !b.is_local && !b.tracked));
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
        let their_change = after
            .bookmarks
            .iter()
            .find(|b| b.name == "theirs" && b.is_local)
            .unwrap()
            .target
            .clone();

        // #10 in its turn: built on the earlier copy of #9's change, it
        // comes onto the copy that is here.
        let outcome = take_over(&backend, root, "next", 10, Some("kim"), "theirs").unwrap();
        assert!(
            outcome.summary.contains(&format!(
                "It was built on an earlier copy of {their_change}, so its one change was rebased \
                 onto \u{201c}theirs\u{201d} as it is here, here only"
            )),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
        assert_eq!(after.taken_over.iter().map(|t| t.number).collect::<Vec<_>>(), [9, 10]);
        let next_bookmark = after.bookmarks.iter().find(|b| b.name == "next" && b.is_local).unwrap();
        let next_node = after.nodes.iter().find(|n| n.id == next_bookmark.target).unwrap();
        assert_eq!(next_node.parents, std::slice::from_ref(&their_change));
        // Published, each is on the one below, with nothing between.
        backend
            .push_bookmarks(root, &["theirs".into(), "next".into()], None)
            .unwrap();
        assert_eq!(
            git(bare.path(), &["rev-parse", "next^"]),
            bare_branch(bare.path(), "theirs").unwrap()
        );
        assert_eq!(
            git(bare.path(), &["rev-parse", "theirs^"]),
            bare_branch(bare.path(), "upper").unwrap()
        );
    }

    /// Work of the user's own on that other branch could not stay behind
    /// with it. The take-over is refused, with that work named and
    /// nothing changed.
    #[test]
    fn a_take_over_does_not_move_another_branch_of_theirs_to_carry_the_users_work() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let earlier = bare_branch(bare.path(), "upper").unwrap();
        let theirs =
            bare_change(bare.path(), "theirs", &earlier, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
        bare_change(bare.path(), "next", &theirs, "next: on theirs", &[("next.txt", "n\n")], &[]);
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();
        // The user builds on #10.
        let team = backend.open_with(root, &SnapshotView::All).unwrap();
        let on_next = team.nodes.iter().find(|n| n.description == "next: on theirs").unwrap().id.clone();
        let (mine, _) = record_change(root, &backend, &on_next, "mine: on next", &[("m.txt", "m\n")]);
        backend.create_bookmark(root, "mine", &mine).unwrap();
        // That leaves a working copy on `mine`; it is parked elsewhere so
        // that the bookmark is all there is to name.
        backend.new_change(root, &lower).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not apply the change: theirs@origin has to be rebased to rest on \
             \u{201c}upper\u{201d} as it is here, and next@origin builds on it with work of yours \
             on top: \u{201c}mine\u{201d}. The rebase would leave that work on the commits it \
             replaces. Move it off first. Nothing was changed"
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);
    }

    /// A commit that is immutable for a reason of its own is not
    /// rewritten because a take-over would like it elsewhere: here their
    /// commit carries a tag. Refused with the commit named, from inside
    /// the operation, and nothing of it is left: no bookmark and no
    /// record.
    #[test]
    fn a_take_over_never_rewrites_what_is_immutable_for_a_reason_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let earlier = bare_branch(bare.path(), "upper").unwrap();
        let theirs =
            bare_change(bare.path(), "theirs", &earlier, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
        git(bare.path(), &["tag", "v1", &theirs]);
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin has to be rebased to rest on \
                 \u{201c}upper\u{201d} as it is here, and {} \u{201c}theirs: a helping \
                 change\u{201d} cannot be rewritten: it is immutable here for a reason of its own \
                 (a tag, your immutable_heads(), or another branch that ends on it). Nothing was \
                 changed",
                &theirs[..8]
            )
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);

        // The same for a commit that another branch of someone else's
        // ends on, inside theirs: it is that branch's too.
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let earlier = bare_branch(bare.path(), "upper").unwrap();
        let inner =
            bare_change(bare.path(), "theirs", &earlier, "theirs: first", &[("one.txt", "1\n")], &[]);
        bare_change(bare.path(), "theirs", &inner, "theirs: second", &[("two.txt", "2\n")], &[]);
        git(bare.path(), &["update-ref", "refs/heads/inner", &inner]);
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();
        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
        assert!(
            err.to_string().contains(&format!(
                "{} \u{201c}theirs: first\u{201d} cannot be rewritten: it is immutable here for \
                 a reason of its own",
                &inner[..8]
            )),
            "{err}"
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);
    }

    /// Their commit added a file, the user's topic grew from it, and they
    /// built on that topic. The user has moved the topic off their
    /// commits since. Bringing their branch onto the topic as it is now
    /// would leave those commits behind. The one that landed in the
    /// meantime is on trunk, and that accounts for it. The other is
    /// nowhere else: not in the topic, not on trunk. The next push would
    /// take their file out of their branch. So nothing happens, and that
    /// commit is named, alone. Once it has landed too, nothing is in the
    /// way.
    #[test]
    fn a_take_over_that_would_leave_a_commit_of_theirs_behind_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        backend.push_bookmarks(root, &["main".into()], None).unwrap();
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        let landed_since = bare_change(
            bare.path(),
            "peer",
            &main_commit,
            "peer: lands in the meantime",
            &[("landed.txt", "l\n")],
            &[],
        );
        let peer = bare_change(
            bare.path(),
            "peer",
            &landed_since,
            "peer: a file of theirs",
            &[("peer.txt", "p\n")],
            &[],
        );
        backend.git_fetch(root, None).unwrap();
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let on_peer = all.nodes.iter().find(|n| n.description == "peer: a file of theirs").unwrap().id.clone();
        let (topic, _) = record_change(root, &backend, &on_peer, "topic", &[("topic.txt", "t\n")]);
        backend.create_bookmark(root, "topic", &topic).unwrap();
        backend.push_bookmarks(root, &["topic".into()], None).unwrap();
        let topic_commit = bare_branch(bare.path(), "topic").unwrap();
        // Their first commit lands, by squash, and the topic goes onto
        // that trunk, off their commits. All before their branch is seen.
        let on_trunk = bare_change(
            bare.path(),
            "main",
            &main_commit,
            "peer: lands in the meantime (#7)",
            &[("landed.txt", "l\n")],
            &[],
        );
        backend.git_fetch(root, None).unwrap();
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let trunk_node = all.nodes.iter().find(|n| on_trunk.starts_with(&n.commit_id)).unwrap().id.clone();
        backend.rebase_change(root, &topic, &trunk_node).unwrap();
        backend.push_bookmarks(root, &["topic".into()], None).unwrap();
        bare_change(bare.path(), "theirs", &topic_commit, "theirs: on topic", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "topic").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin cannot be brought onto \
                 \u{201c}topic\u{201d} as it is here without leaving a commit behind: {} \
                 \u{201c}peer: a file of theirs\u{201d}. It is under its changes, not in \
                 \u{201c}topic\u{201d} and not on trunk, so the branch would lose it at the next \
                 push. Nothing was changed",
                &peer[..8]
            )
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);

        // Their file lands as well. The topic stays where it is: what
        // accounts for the commit now is trunk as it is.
        bare_change(
            bare.path(),
            "main",
            &on_trunk,
            "peer: a file of theirs (#8)",
            &[("peer.txt", "p\n")],
            &[],
        );
        backend.git_fetch(root, None).unwrap();
        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "topic").unwrap();
        assert!(
            outcome.summary.contains("so its one change was rebased onto \u{201c}topic\u{201d}"),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.parents, std::slice::from_ref(&topic));
    }

    /// Their branch merges in a commit that sits beside its line. Moved,
    /// the merge would keep that commit, and the earlier copy under it,
    /// in its history: there is no one place to bring such a branch to,
    /// and it is refused with both commits named.
    #[test]
    fn a_branch_whose_changes_are_not_one_line_is_not_brought_anywhere() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let earlier = bare_branch(bare.path(), "upper").unwrap();
        let on_line =
            bare_change(bare.path(), "theirs", &earlier, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
        let beside =
            bare_change(bare.path(), "side", &earlier, "theirs: beside", &[("side.txt", "s\n")], &[]);
        let tree = git(bare.path(), &["rev-parse", &format!("{on_line}^{{tree}}")]);
        let both = git(
            bare.path(),
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &tree,
                "-p",
                &on_line,
                "-p",
                &beside,
                "-m",
                "theirs: both",
            ],
        );
        git(bare.path(), &["update-ref", "refs/heads/theirs", &both]);
        git(bare.path(), &["update-ref", "-d", "refs/heads/side"]);
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin has to be rebased to rest on \
                 \u{201c}upper\u{201d} as it is here, and {} \u{201c}theirs: both\u{201d} merges \
                 in {} \u{201c}theirs: beside\u{201d}, which is beside its line: there is no one \
                 place to bring its changes to. Nothing was changed",
                &both[..8],
                &beside[..8]
            )
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);
    }

    /// Their change sits on `upper` as it is now, and their branch merges
    /// in the earlier copy of `upper` beside it. By its line the branch
    /// rests on its base, and it carries the same change of the user's
    /// twice all the same. Taken over as it is, that would be a divergent
    /// change under a bookmark here; it cannot be rebased out of a merge
    /// either. Refused, with the merge and the earlier copy named.
    #[test]
    fn a_branch_that_merges_in_an_earlier_copy_beside_its_line_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let earlier = bare_branch(bare.path(), "upper").unwrap();
        backend.describe(root, &upper, "upper, reworded since").unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        let current = bare_branch(bare.path(), "upper").unwrap();
        let on_line =
            bare_change(bare.path(), "theirs", &current, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
        let tree = git(bare.path(), &["rev-parse", &format!("{on_line}^{{tree}}")]);
        let both = git(
            bare.path(),
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &tree,
                "-p",
                &on_line,
                "-p",
                &earlier,
                "-m",
                "theirs: with upper as it was",
            ],
        );
        git(bare.path(), &["update-ref", "refs/heads/theirs", &both]);
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin has to be rebased to rest on \
                 \u{201c}upper\u{201d} as it is here, and {} \u{201c}theirs: with upper as it \
                 was\u{201d} merges in {} \u{201c}upper\u{201d}, which is beside its line: there \
                 is no one place to bring its changes to. Nothing was changed",
                &both[..8],
                &earlier[..8]
            )
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);
    }

    /// What landed is looked for where the user's stack left trunk, too.
    /// That is where a landing put the stack, and it holds what landed
    /// then as it landed. Here trunk has rewritten the landed line since,
    /// and the user's own change above rewrites it as well: neither trunk
    /// as it is nor the base as it is shows the landed commit any more,
    /// and it is accounted for all the same.
    #[test]
    fn what_landed_is_found_where_the_stack_left_trunk_whatever_changed_since() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        let (lower, _) = record_change(root, &backend, &first, "lower", &[("lower.txt", "l\n")]);
        let (upper, _) = record_change(
            root,
            &backend,
            &lower,
            "upper",
            &[("lower.txt", "l, and upper's word\n"), ("upper.txt", "u\n")],
        );
        backend.create_bookmark(root, "lower", &lower).unwrap();
        backend.create_bookmark(root, "upper", &upper).unwrap();
        let names = ["main".to_owned(), "lower".to_owned(), "upper".to_owned()];
        backend.push_bookmarks(root, &names, None).unwrap();
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        // `lower` lands, and the stack goes onto the squash.
        let squash = bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.delete_bookmark(root, "lower").unwrap();
        backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
        // Trunk goes on, over the very line that landed.
        bare_change(bare.path(), "main", &squash, "later: another word", &[("lower.txt", "rewritten\n")], &[]);
        bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.contains("so its one change was rebased onto \u{201c}upper\u{201d}"),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
        assert!(!their_node.has_conflict);
    }

    /// The user folded `lower` into `upper`, the change above it, after
    /// their branch was built on the two. What their branch carries of
    /// `lower` is no earlier copy of anything by its id, and it is not on
    /// trunk. Its content is in the base as it is, and that accounts for
    /// it.
    #[test]
    fn a_change_folded_into_the_one_above_is_accounted_for_by_the_base() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend
            .squash_into(
                root,
                &lower,
                &[SplitSelection {
                    path: "lower.txt".into(),
                    hunks: None,
                }],
                &upper,
            )
            .unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.contains(&format!(
                "It was built on an earlier copy of {upper}, so its one change was rebased onto \
                 \u{201c}upper\u{201d} as it is here, here only"
            )),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.description, "theirs: on top");
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    }

    /// The change under theirs was amended after they built on it, and
    /// landed then, by squash. What their branch carries of it is the
    /// earlier copy: not in the stack any more, and not what trunk has.
    /// Its later copy, made here, is what landed, and that accounts for
    /// it: their change comes onto the stack and nothing is refused.
    #[test]
    fn a_change_that_was_amended_and_landed_since_is_accounted_for() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        // `lower` gets another line, which rebases `upper`; both are
        // pushed, and `lower` lands.
        backend.edit_change(root, &lower).unwrap();
        std::fs::write(root.join("lower.txt"), "l\nand more\n").unwrap();
        backend.refresh(root).unwrap();
        backend.new_change(root, &upper).unwrap();
        backend
            .push_bookmarks(root, &["lower".into(), "upper".into()], None)
            .unwrap();
        let landed = bare_branch(bare.path(), "lower").unwrap();
        bare_squash(bare.path(), &landed, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&landed))
            .unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.delete_bookmark(root, "lower").unwrap();
        backend.abandon_landed(root, std::slice::from_ref(&landed)).unwrap();
        // Their branch, on the stack as it was before all that.
        let theirs =
            bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.contains(&format!(
                "It was built on an earlier copy of {upper}, so its one change was rebased onto \
                 \u{201c}upper\u{201d} as it is here, here only"
            )),
            "{}",
            outcome.summary
        );
        let after = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
        assert!(!their_node.has_conflict);
        assert!(!after.nodes.iter().any(|n| n.id == lower));
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
    }

    /// A branch of two commits that landed as one squash is in trunk as
    /// a whole. The first of the two alone is not: the second rewrote its
    /// line. They are judged together, and their branch comes onto the
    /// stack.
    #[test]
    fn commits_that_landed_as_one_squash_are_accounted_for_together() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        let (one, _) = record_change(root, &backend, &first, "lower, one", &[("f.txt", "one\n")]);
        let (two, _) = record_change(root, &backend, &one, "lower, two", &[("f.txt", "two\n")]);
        let (upper, _) = record_change(root, &backend, &two, "upper", &[("upper.txt", "u\n")]);
        backend.create_bookmark(root, "lower", &two).unwrap();
        backend.create_bookmark(root, "upper", &upper).unwrap();
        let names = ["main".to_owned(), "lower".to_owned(), "upper".to_owned()];
        backend.push_bookmarks(root, &names, None).unwrap();
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        let landed = bare_branch(bare.path(), "lower").unwrap();
        let squash = bare_squash(bare.path(), &landed, "lower (#1)");
        backend.git_fetch(root, None).unwrap();
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let on_squash = all.nodes.iter().find(|n| squash.starts_with(&n.commit_id)).unwrap().id.clone();
        backend.rebase_change(root, &upper, &on_squash).unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.delete_bookmark(root, "lower").unwrap();
        backend.abandon_changes(root, &[two.clone(), one.clone()]).unwrap();
        bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.contains("so its one change was rebased onto \u{201c}upper\u{201d}"),
            "{}",
            outcome.summary
        );
        let after = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    }

    /// Two patches of theirs, and the first has landed on trunk since, as
    /// an ordinary commit. The user's stack was moved onto that trunk. A
    /// take-over replays what is theirs and not there yet: the first
    /// patch comes out empty and is left out, so the published branch
    /// holds it once.
    #[test]
    fn a_change_of_theirs_that_landed_already_is_not_replayed() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        let landed = bare_change(
            bare.path(),
            "main",
            &main_commit,
            "theirs: first (#8)",
            &[("first.txt", "1\n")],
            &[],
        );
        backend.git_fetch(root, None).unwrap();
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let on_landed = all.nodes.iter().find(|n| landed.starts_with(&n.commit_id)).unwrap().id.clone();
        backend.rebase_change(root, &lower, &on_landed).unwrap();
        backend
            .push_bookmarks(root, &["lower".into(), "upper".into()], None)
            .unwrap();
        let first =
            bare_change(bare.path(), "theirs", &built_on, "theirs: first", &[("first.txt", "1\n")], &[]);
        let second =
            bare_change(bare.path(), "theirs", &first, "theirs: second", &[("second.txt", "2\n")], &[]);
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert_eq!(
            outcome.summary,
            format!(
                "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was \
                 pushed. It was built on an earlier copy of {upper}, so its one change was \
                 rebased onto \u{201c}upper\u{201d} as it is here, here only; the next Publish \
                 pushes that. One change was left out: \u{201c}upper\u{201d} holds it already"
            )
        );
        let after = backend.open(root).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.description, "theirs: second");
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), second);
        // Published: their first patch is in the history once, on trunk.
        backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
        assert_eq!(
            git(bare.path(), &["log", "--format=%s", "main..theirs"]),
            "theirs: second\nupper\nlower"
        );
    }

    /// A branch whose only change has landed has nothing left to take
    /// over once that change is left out. It is refused, and nothing of
    /// the attempt stays: no bookmark, no record, no operation.
    #[test]
    fn a_branch_whose_only_change_landed_already_has_nothing_to_take_over() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, _upper) = pushed_pair(root, bare.path(), &backend);
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        let landed = bare_change(
            bare.path(),
            "main",
            &main_commit,
            "theirs: first (#8)",
            &[("first.txt", "1\n")],
            &[],
        );
        backend.git_fetch(root, None).unwrap();
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let on_landed = all.nodes.iter().find(|n| landed.starts_with(&n.commit_id)).unwrap().id.clone();
        backend.rebase_change(root, &lower, &on_landed).unwrap();
        backend
            .push_bookmarks(root, &["lower".into(), "upper".into()], None)
            .unwrap();
        bare_change(bare.path(), "done", &built_on, "theirs: first", &[("first.txt", "1\n")], &[]);
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "done", 8, Some("kim"), "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not apply the change: everything done@origin has is in \u{201c}upper\u{201d} \
             already: there is nothing to take over"
        );
        assert_nothing_was_taken(root, &backend, "done", &last);
    }

    /// The same where trunk has their change under the id it has on
    /// their branch, as a landing that keeps ids leaves it. In the same
    /// form, it is left out, and nothing ends up twice. In another form,
    /// replaying it would make the change divergent, and the take-over is
    /// refused with their commit named and nothing changed.
    #[test]
    fn a_change_of_theirs_that_trunk_has_under_the_same_id_is_not_taken_twice() {
        let change_id = "change-id kkkkllllmmmmnnnnooooppppqqqqrrrr";
        let scenario = |landed_text: &str| {
            let dir = tempfile::tempdir().unwrap();
            let bare = tempfile::tempdir().unwrap();
            let backend = test_backend();
            let root = dir.path();
            build_colocated_repo(root, &backend);
            add_bare_origin(root, bare.path());
            backend.push_bookmarks(root, &["main".into()], None).unwrap();
            let main_commit = bare_branch(bare.path(), "main").unwrap();
            let first = bare_change(
                bare.path(),
                "theirs",
                &main_commit,
                "theirs: first",
                &[("first.txt", "1\n")],
                &[change_id],
            );
            bare_change(bare.path(), "theirs", &first, "theirs: second", &[("second.txt", "2\n")], &[]);
            // On trunk under the same id, in another commit.
            bare_change(
                bare.path(),
                "main",
                &main_commit,
                "theirs: first (#8)",
                &[("first.txt", landed_text)],
                &[change_id],
            );
            backend.git_fetch(root, None).unwrap();
            let last = backend.open(root).unwrap().operations[0].id.clone();
            let result = take_over(&backend, root, "theirs", 9, Some("kim"), "main");
            (dir, backend, first, last, result)
        };

        let (dir, backend, _first, _last, result) = scenario("1\n");
        assert_eq!(
            result.unwrap().summary,
            "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was pushed. \
             It carried a change that trunk has already, so its one change was rebased onto \
             \u{201c}main\u{201d} as it is here, here only; the next Publish pushes that. One \
             change was left out: \u{201c}main\u{201d} holds it already"
        );
        let after = backend.open(dir.path()).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.description, "theirs: second");

        let (dir, backend, first, last, result) = scenario("as it landed\n");
        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "Could not apply the change: theirs@origin has a change that \u{201c}main\u{201d} \
                 has already, in another form: {} \u{201c}theirs: first\u{201d}. Which of the two \
                 stands is yours to decide. Nothing was changed",
                &first[..8]
            )
        );
        assert_nothing_was_taken(dir.path(), &backend, "theirs", &last);
    }

    /// Whose a commit is, is told from the pull request's base, and a
    /// bookmark that happens to sit on their head changes nothing of it:
    /// here the one a review fetch leaves. The stale branch is brought
    /// onto its base all the same.
    #[test]
    fn a_review_bookmark_on_their_head_does_not_make_their_commits_the_users() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (upper, _earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let their_node = all
            .nodes
            .iter()
            .find(|n| n.description == "theirs: a helping change")
            .unwrap()
            .id
            .clone();
        backend.create_bookmark(root, "pr/9", &their_node).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.contains("rebased onto \u{201c}upper\u{201d} as it is here"),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    }

    /// The base has gone on since their branch was built: the user added
    /// a change to `upper`. Their branch sits beside that change, in the
    /// middle of `upper`, and published from there it would be a part of
    /// some other stack than the one its pull request names. It is
    /// brought onto `upper` as it is.
    #[test]
    fn a_branch_whose_base_has_gone_on_is_brought_onto_it() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        let (more, _) = record_change(root, &backend, &upper, "upper, part two", &[("two.txt", "2\n")]);
        backend.move_bookmark(root, "upper", &more).unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        let one =
            bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
        bare_change(bare.path(), "theirs", &one, "theirs: and more", &[("more.txt", "m\n")], &[]);
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert_eq!(
            outcome.summary,
            "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was pushed. \
             \u{201c}upper\u{201d} has gone on since it was built, so its 2 changes were rebased \
             onto \u{201c}upper\u{201d} as it is here, here only; the next Publish pushes that"
        );
        let after = backend.open(root).unwrap();
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let top = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(top.description, "theirs: and more");
        let bottom = after.nodes.iter().find(|n| n.id == top.parents[0]).unwrap();
        assert_eq!(bottom.description, "theirs: on top");
        assert_eq!(bottom.parents, std::slice::from_ref(&more));
    }

    /// Their pull request names `upper` as its base, and their branch
    /// reaches `upper` only through the second parent of a merge: by
    /// first parents, the line a stack follows, it sits on trunk. There
    /// is no one place to bring a merge to, so it is refused rather than
    /// taken over into some other stack.
    #[test]
    fn a_branch_that_reaches_its_base_only_beside_its_line_is_not_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        let tree = git(bare.path(), &["rev-parse", &format!("{upper_commit}^{{tree}}")]);
        let knot = git(
            bare.path(),
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &tree,
                "-p",
                &main_commit,
                "-p",
                &upper_commit,
                "-m",
                "theirs: upper, merged into trunk",
            ],
        );
        git(bare.path(), &["update-ref", "refs/heads/theirs", &knot]);
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin has to be rebased to rest on \
                 \u{201c}upper\u{201d} as it is here, and its bottom change {} \u{201c}theirs: \
                 upper, merged into trunk\u{201d} is a merge: there is no one place to bring its \
                 changes to. Nothing was changed",
                &knot[..8]
            )
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);
    }

    /// A branch with more commits than a take-over reads is not judged
    /// by the ones it did read: it is refused.
    #[test]
    fn a_branch_too_long_to_check_is_not_taken_over() {
        use std::io::Write as _;
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_upper, earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
        // 501 commits of theirs on the earlier copy.
        let mut stream = String::new();
        for index in 0..501 {
            let message = format!("theirs: step {index}");
            stream.push_str("commit refs/heads/long\n");
            stream.push_str("committer Upstream <upstream@example.com> 1700000000 +0000\n");
            stream.push_str(&format!("data {}\n{message}\n", message.len()));
            if index == 0 {
                stream.push_str(&format!("from {earlier}\n"));
            }
            let text = format!("{index}\n");
            stream.push_str(&format!("M 100644 inline long.txt\ndata {}\n{text}\n", text.len()));
        }
        let mut import = std::process::Command::new("git")
            .arg("-C")
            .arg(bare.path())
            .args(["fast-import", "--quiet"])
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        import.stdin.take().unwrap().write_all(stream.as_bytes()).unwrap();
        assert!(import.wait().unwrap().success());
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "long", 10, Some("kim"), "upper").unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not apply the change: long@origin has more than 500 commits that are not in \
             \u{201c}upper\u{201d}: too many to check that taking it over loses nothing"
        );
        let after = backend.open(root).unwrap();
        assert!(!after.bookmarks.iter().any(|b| b.name == "long" && b.is_local));
        assert_eq!(after.operations[0].id, last);
    }

    /// The user squashed `upper` into `lower` after their branch was
    /// built on it. Their branch still carries `upper` as a commit of its
    /// own, and replayed it would come back, empty, under their change.
    /// What comes out empty is in the base already and is left out.
    #[test]
    fn a_change_the_user_squashed_away_does_not_come_back_with_their_branch() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (lower, upper) = pushed_pair(root, bare.path(), &backend);
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.squash_change(root, &upper).unwrap();
        backend
            .push_bookmarks(root, &["lower".into(), "upper".into()], None)
            .unwrap();
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert_eq!(
            outcome.summary,
            format!(
                "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was \
                 pushed. It was built on an earlier copy of {lower}, so its one change was \
                 rebased onto \u{201c}upper\u{201d} as it is here, here only; the next Publish \
                 pushes that. One change was left out: \u{201c}upper\u{201d} holds it already"
            )
        );
        let after = backend.open(root).unwrap();
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(their_node.description, "theirs: on top");
        assert_eq!(their_node.parents, std::slice::from_ref(&lower));
    }

    /// A later copy of a commit, made here, accounts for it only when
    /// that copy has reached the base or trunk. Here the user took their
    /// file out of a local copy of their commit and discarded that edit:
    /// the copy changes nothing, so it would be "in" trunk wherever one
    /// asked, and it has reached nowhere. Their commit is still the only
    /// place their file is, and the take-over is refused and names it.
    #[test]
    fn a_copy_of_their_commit_that_was_emptied_here_and_discarded_accounts_for_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        backend.push_bookmarks(root, &["main".into()], None).unwrap();
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        let peer = bare_change(
            bare.path(),
            "peer",
            &main_commit,
            "peer: a file of theirs",
            &[("peer.txt", "p\n")],
            &[],
        );
        backend.git_fetch(root, None).unwrap();
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let on_peer = all.nodes.iter().find(|n| n.description == "peer: a file of theirs").unwrap().id.clone();
        let (topic, _) = record_change(root, &backend, &on_peer, "topic", &[("topic.txt", "t\n")]);
        backend.create_bookmark(root, "topic", &topic).unwrap();
        backend.push_bookmarks(root, &["topic".into()], None).unwrap();
        let topic_commit = bare_branch(bare.path(), "topic").unwrap();
        backend.rebase_change(root, &topic, &first).unwrap();
        backend.push_bookmarks(root, &["topic".into()], None).unwrap();
        // Their commit, edited here as `--ignore-immutable` allows: the
        // file is taken out, and the edit is thrown away.
        write_repo_config(
            root,
            "[revset-aliases]\n'immutable_heads()' = 'present(trunk())'\n",
        );
        backend.edit_change(root, &on_peer).unwrap();
        std::fs::remove_file(root.join("peer.txt")).unwrap();
        backend.refresh(root).unwrap();
        backend.new_change(root, &topic).unwrap();
        backend.abandon_change(root, &on_peer).unwrap();
        write_repo_config(root, "");
        bare_change(bare.path(), "theirs", &topic_commit, "theirs: on topic", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();

        let err = take_over(&backend, root, "theirs", 9, Some("kim"), "topic").unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin cannot be brought onto \
                 \u{201c}topic\u{201d} as it is here without leaving a commit behind: {} \
                 \u{201c}peer: a file of theirs\u{201d}. It is under its changes, not in \
                 \u{201c}topic\u{201d} and not on trunk, so the branch would lose it at the next \
                 push. Nothing was changed",
                &peer[..8]
            )
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);
    }

    /// A bookmark here that sits on their changes counts as the user's
    /// and is rebased with them: a branch of the user's own, or the
    /// bookmark a review fetch left on a pull request that was built on
    /// theirs. The rebase is not of their pull request alone then, and
    /// its result names what went along.
    #[test]
    fn a_take_over_names_the_bookmarks_here_that_were_rebased_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_upper, _earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        let their_node = all
            .nodes
            .iter()
            .find(|n| n.description == "theirs: a helping change")
            .unwrap()
            .id
            .clone();
        let (mine, _) = record_change(root, &backend, &their_node, "mine: on theirs", &[("m.txt", "m\n")]);
        backend.create_bookmark(root, "mine", &mine).unwrap();
        backend.create_bookmark(root, "pr/12", &mine).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.ends_with(
                "the next Publish pushes that. \u{201c}mine\u{201d} and \u{201c}pr/12\u{201d} sit \
                 on it and were rebased with it, here only"
            ),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        let theirs = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        let mine_node = after.nodes.iter().find(|n| n.id == mine).unwrap();
        assert_eq!(mine_node.parents, std::slice::from_ref(&theirs.target));
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
    }

    /// A rebase can leave conflicts, and a take-over that made one says
    /// so, before a publish finds them.
    #[test]
    fn a_take_over_says_when_its_rebase_left_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let built_on = bare_branch(bare.path(), "upper").unwrap();
        bare_change(
            bare.path(),
            "theirs",
            &built_on,
            "theirs: another word",
            &[("upper.txt", "theirs\n")],
            &[],
        );
        backend.edit_change(root, &upper).unwrap();
        std::fs::write(root.join("upper.txt"), "mine\n").unwrap();
        backend.refresh(root).unwrap();
        backend.new_change(root, &upper).unwrap();
        backend.push_bookmarks(root, &["upper".into()], None).unwrap();
        backend.git_fetch(root, None).unwrap();

        let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(
            outcome.summary.ends_with(
                "the next Publish pushes that. One change was left with conflicts: resolve it \
                 before you publish"
            ),
            "{}",
            outcome.summary
        );
        let after = backend.open(root).unwrap();
        let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
        assert!(after.nodes.iter().find(|n| n.id == bookmark.target).unwrap().has_conflict);
    }

    /// The branch that is taken over is the pull request as GitHub has
    /// it. A fetch can succeed and not bring it, and its author can push
    /// in between: a branch that is not at the pull request's head is
    /// refused, with what to do.
    #[test]
    fn a_take_over_refuses_a_branch_that_is_not_where_the_pull_request_is() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs =
            bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();
        // They push once more, and this repository does not fetch it.
        let pushed_since =
            bare_change(bare.path(), "theirs", &theirs, "theirs: one more", &[("more.txt", "m\n")], &[]);
        let last = backend.open(root).unwrap().operations[0].id.clone();
        let request = |head| TakeOverRequest {
            bookmark: "theirs",
            remote: "origin",
            number: 9,
            author: Some("kim"),
            base: "upper",
            head,
        };

        let err = backend.take_over_branch(root, &request(Some(&pushed_since))).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: theirs@origin is at {} here, and #9 was at {} on \
                 GitHub when this was planned: the fetch did not bring it, or it was pushed to \
                 since. Fetch that branch (jj git fetch --branch theirs) and take it over again",
                &theirs[..8],
                &pushed_since[..8]
            )
        );
        assert_nothing_was_taken(root, &backend, "theirs", &last);
        // At the head GitHub names, in full or abbreviated, it is taken.
        backend.take_over_branch(root, &request(Some(&theirs[..10]))).unwrap();
        assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);
    }

    /// A take-over that rebased their branch is here only until the next
    /// Publish. When its author pushes once more before that, the fetch
    /// brings their new commit on the branch as it was: the bookmark is
    /// conflicted, and the earlier copies are back in view under a branch
    /// that is a bookmark here now, so the user's own `upper` reads as
    /// divergent too. The way out the refusals name works: their new
    /// commit goes onto the branch as it is here, the bookmark onto that,
    /// and the earlier copies are abandoned. What is published then is
    /// every change once, theirs on the user's current ones.
    #[test]
    fn a_push_of_theirs_after_a_rebasing_take_over_is_brought_together_by_rebasing_it() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_upper, _earlier, theirs) = stale_theirs(root, bare.path(), &backend);
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        let more =
            bare_change(bare.path(), "theirs", &theirs, "theirs: one more", &[("more.txt", "m\n")], &[]);
        backend.git_fetch(root, None).unwrap();

        let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
        let conflict = snapshot
            .conflicts
            .iter()
            .find(|c| c.id == "bookmark-theirs")
            .expect("the bookmark is conflicted");
        let here = conflict.targets[0].clone();
        let node = |description: &str, with_bookmark: bool| {
            snapshot
                .nodes
                .iter()
                .find(|n| n.description == description && n.bookmarks.is_empty() != with_bookmark)
                .unwrap_or_else(|| panic!("{description} {with_bookmark}"))
        };
        // The user's own change is here twice, and so is theirs.
        assert!(node("upper, reworded since", true).diverged_here());
        let earlier_upper = node("upper", false);
        assert!(earlier_upper.diverged_here());
        let earlier_theirs = node("theirs: a helping change", false);
        assert!(earlier_theirs.diverged_here());
        let their_new = node("theirs: one more", true).id.clone();
        assert!(more.starts_with(&node("theirs: one more", true).commit_id));

        // Rebase their new commit onto the branch as it is here, point
        // the bookmark at the result, abandon the earlier copies.
        backend.rebase_change(root, &their_new, &here).unwrap();
        backend.move_bookmark(root, "theirs", &their_new).unwrap();
        backend
            .abandon_changes(root, &[earlier_theirs.id.clone(), earlier_upper.id.clone()])
            .unwrap();
        let after = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(after.conflicts.is_empty(), "{:?}", after.conflicts);
        assert!(
            after.nodes.iter().all(|n| !n.is_divergent),
            "{:?}",
            after.nodes.iter().map(|n| (&n.id, &n.description, n.is_divergent)).collect::<Vec<_>>()
        );
        // The push goes through under the lease on what was fetched, and
        // the branch is their two changes on `upper` as it is now.
        backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
        assert_eq!(
            git(bare.path(), &["log", "--format=%s", "main..theirs"]),
            "theirs: one more\ntheirs: a helping change\nupper, reworded since\nlower"
        );
        assert_eq!(
            git(bare.path(), &["rev-parse", "theirs~2"]),
            bare_branch(bare.path(), "upper").unwrap()
        );
    }

    /// The state a landing must not go through: a stale branch of theirs
    /// made a bookmark as it is (tracked by hand, without the take-over).
    /// The earlier copy of the user's change sits in their branch, under
    /// a bookmark of this repository, and both copies read as divergent
    /// here. Publish refuses to push such a change, and Land refuses a
    /// stack that holds one.
    #[test]
    fn a_stale_branch_tracked_by_hand_holds_a_change_that_is_divergent_here() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_upper, earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
        // Before: the earlier copy is only what their branch still has.
        let before = backend.open(root).unwrap();
        let upper_node = before.nodes.iter().find(|n| n.description == "upper, reworded since").unwrap();
        assert!(!upper_node.diverged_here());

        backend.track_bookmark(root, "theirs", "origin").unwrap();
        let snapshot = backend.open(root).unwrap();
        let their_node = snapshot.nodes.iter().find(|n| n.bookmarks == ["theirs"]).unwrap();
        let under_theirs = snapshot.nodes.iter().find(|n| n.id == their_node.parents[0]).unwrap();
        assert!(earlier.starts_with(&under_theirs.commit_id));
        assert_eq!(under_theirs.description, "upper");
        assert!(under_theirs.diverged_here());
        let upper_node = snapshot.nodes.iter().find(|n| n.description == "upper, reworded since").unwrap();
        assert!(upper_node.diverged_here());
    }

    /// A repository can be set to fetch only some branches from a remote,
    /// and then a fetch that succeeds leaves their branch where it was
    /// seen last. The fetch a take-over makes names the branch, so it
    /// comes all the same, and the take-over is of the pull request as
    /// GitHub has it.
    #[test]
    fn a_fetch_for_a_take_over_brings_the_branch_whatever_the_repository_fetches() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs =
            bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();
        write_repo_config(root, "[remotes.origin]\nfetch-bookmarks = \"main\"\n");
        let pushed_since =
            bare_change(bare.path(), "theirs", &theirs, "theirs: one more", &[("more.txt", "m\n")], &[]);
        let seen = |root: &Path| git(root, &["rev-parse", "refs/remotes/origin/theirs"]);

        // An ordinary fetch succeeds, and their branch is where it was.
        backend.git_fetch(root, Some(&["origin".to_owned()])).unwrap();
        assert_eq!(seen(root), theirs);
        backend.git_fetch_branch(root, "origin", "theirs").unwrap();
        assert_eq!(seen(root), pushed_since);
        backend
            .take_over_branch(
                root,
                &TakeOverRequest {
                    bookmark: "theirs",
                    remote: "origin",
                    number: 9,
                    author: Some("kim"),
                    base: "upper",
                    head: Some(&pushed_since),
                },
            )
            .unwrap();
        // A branch the remote does not have is no error of the fetch.
        backend.git_fetch_branch(root, "origin", "no-such-branch").unwrap();
    }

    /// A remote can turn a push down by a rule of its own: a protected
    /// branch, a hook, here a rule against rewriting. The branch is where
    /// the last fetch saw it and nobody pushed to it, and the refusal
    /// says that, with the remote's reason. It is not told as a branch
    /// that moved, which for a branch that was taken over would read as
    /// its author having pushed again.
    #[test]
    fn a_push_the_remote_turned_down_is_not_told_as_a_branch_that_moved() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs =
            bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        let change = backend
            .open(root)
            .unwrap()
            .bookmarks
            .iter()
            .find(|b| b.name == "theirs" && b.is_local)
            .unwrap()
            .target
            .clone();
        backend.describe(root, &change, "theirs: on top, reworded").unwrap();
        git(bare.path(), &["config", "receive.denyNonFastForwards", "true"]);

        let err = backend
            .push_bookmarks(root, &["theirs".into()], None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("origin turned down the push of theirs")
                && err.contains("the branch is where the last fetch saw it"),
            "{err}"
        );
        assert!(!err.contains("moved on the remote"), "{err}");
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
    }

    /// Giving back removes the bookmark here, and a bookmark that another
    /// remote follows too would then be a deletion waiting for the next
    /// push there. It is refused until that is undone. So is giving back
    /// for another pull request than the one the branch was taken over
    /// for, and giving back while a change of the user's with something
    /// in it sits on the branch.
    #[test]
    fn giving_back_refuses_what_would_delete_or_strand_or_is_not_what_was_taken() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs =
            bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
        // Another branch of someone else's sits on theirs throughout. It
        // is no work of the user's, and never what stops a give-back.
        bare_change(bare.path(), "next", &theirs, "next: on theirs", &[("next.txt", "n\n")], &[]);
        add_bare_remote(root, bare.path(), "other");
        backend.git_fetch(root, None).unwrap();
        backend.git_fetch(root, Some(&["other".to_owned()])).unwrap();
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();

        // Another pull request's number.
        let err = backend.give_back_branch(root, "theirs", "origin", 12).unwrap_err();
        assert!(
            err.to_string().contains("was taken over for #9, not for #12"),
            "{err}"
        );
        // Followed on a second remote.
        backend.track_bookmark(root, "theirs", "other").unwrap();
        let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not apply the change: \u{201c}theirs\u{201d} follows theirs@other too: given \
             back, the next push there would delete that branch. Stop following it there first \
             (jj bookmark untrack theirs@other)"
        );
        assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);
        backend.untrack_bookmark(root, "theirs", "other").unwrap();
        // A working copy on the branch with something in it.
        let their_change = backend
            .open(root)
            .unwrap()
            .bookmarks
            .iter()
            .find(|b| b.name == "theirs" && b.is_local)
            .unwrap()
            .target
            .clone();
        backend.new_change(root, &their_change).unwrap();
        std::fs::write(root.join("mine.txt"), "m\n").unwrap();
        let working_copy = backend.refresh(root).unwrap().working_copy;
        let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not apply the change: {working_copy} of yours sits on \
                 \u{201c}theirs\u{201d}: given back, that work would rest on someone else's \
                 branch. Move it off first, or keep \u{201c}theirs\u{201d}"
            )
        );
        // With nothing in it, it is no work to strand.
        std::fs::remove_file(root.join("mine.txt")).unwrap();
        backend.refresh(root).unwrap();
        backend.give_back_branch(root, "theirs", "origin", 9).unwrap();
        assert!(backend.open(root).unwrap().taken_over.is_empty());
        assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
    }

    /// The app and the command are two processes with one record. Each
    /// holds the record's lock from its read to its write, so one waits
    /// for the other and neither writes a list that lacks the other's
    /// entry.
    #[test]
    fn a_change_to_the_record_waits_for_one_that_is_under_way() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        pushed_pair(root, bare.path(), &backend);
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
        backend.git_fetch(root, None).unwrap();
        let record_dir = root.join(".jj/repo/jiji");
        std::fs::create_dir_all(&record_dir).unwrap();
        let lock = jj_lib::lock::FileLock::lock(record_dir.join("taken-over.lock")).unwrap();
        let held_for = std::time::Duration::from_millis(400);
        let holder = std::thread::spawn(move || {
            std::thread::sleep(held_for);
            drop(lock);
        });
        let started = std::time::Instant::now();
        take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
        assert!(started.elapsed() >= held_for, "{:?}", started.elapsed());
        holder.join().unwrap();
        assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);
    }

    /// Where nothing is taken apart, settled is what jj calls immutable
    /// and no more. Here the user's own helper names nothing, so their
    /// commit, which the user built on and bookmarked above, is mutable
    /// for jj. The landing's rebase then moves the stack as jj would, their
    /// commit with the work that sits on it, and does not stop half-way
    /// over a commit that only jj's default would have protected.
    #[test]
    fn under_a_helper_of_the_users_own_nothing_is_refused_that_jj_allows() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        write_repo_config(
            root,
            "[revset-aliases]\n'untracked_remote_bookmarks()' = 'none()'\n",
        );
        backend.git_fetch(root, None).unwrap();
        let team = backend.open_with(root, &SnapshotView::Team).unwrap();
        let theirs = team.nodes.iter().find(|n| n.description == "theirs: on top").unwrap().id.clone();
        let (mine, _) = record_change(root, &backend, &theirs, "mine on theirs", &[("m.txt", "m\n")]);
        backend.create_bookmark(root, "mine", &mine).unwrap();
        bare_squash(bare.path(), &lower_commit, "lower (#1)");
        backend.git_fetch(root, None).unwrap();

        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        let snapshot = backend.open(root).unwrap();
        let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
        let below = snapshot.nodes.iter().find(|n| n.id == mine_node.parents[0]).unwrap();
        assert_eq!(below.description, "theirs: on top");
        assert_eq!(below.parents.as_slice(), std::slice::from_ref(&upper));
    }

    /// Whose commits are someone else's is read from the repository, not
    /// through a helper the user may have redefined. Here the user's own
    /// `untracked_remote_bookmarks()` names nothing, so their branch makes
    /// nothing immutable and the stack lands as plain mutable work. Their
    /// commit is still theirs: the landing's rebase does not rewrite it.
    #[test]
    fn someone_elses_commits_are_told_by_the_repository_not_by_the_users_helper() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
        let lower_commit = bare_branch(bare.path(), "lower").unwrap();
        let upper_commit = bare_branch(bare.path(), "upper").unwrap();
        let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
        bare_squash(bare.path(), &lower_commit, "lower (#1)");
        write_repo_config(
            root,
            "[revset-aliases]\n'untracked_remote_bookmarks()' = 'none()'\n",
        );
        backend.git_fetch(root, None).unwrap();
        let node = backend.open(root).unwrap().nodes.into_iter().find(|n| n.id == upper).unwrap();
        assert_eq!(node.kind, NodeKind::Mutable);

        let outcome = backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        assert!(
            outcome.summary.ends_with(
                "; theirs@origin still builds on the commits this replaced and was left as it is"
            ),
            "{}",
            outcome.summary
        );
        assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/theirs"]), theirs);
        let all = backend.open_with(root, &SnapshotView::All).unwrap();
        assert!(
            !all.nodes.iter().any(|n| n.description == "theirs: on top"),
            "their commit is neither rewritten nor shown"
        );
    }

    #[test]
    fn team_view_draws_untracked_remote_branches() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());

        // Publish trunk, then a teammate grows a branch on it out-of-band.
        // The fetch imports it as an untracked remote bookmark.
        backend
            .push_bookmarks(dir.path(), &["main".into()], None)
            .unwrap();
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        bare_commit(bare.path(), "teammate-topic", &main_commit, "teammate: new API");
        backend.git_fetch(dir.path(), None).unwrap();

        // The default view hides it: untracked remote bookmarks are
        // immutable, off every workstream.
        let default = backend.open(dir.path()).unwrap();
        assert!(
            !default.nodes.iter().any(|n| n.description == "teammate: new API"),
            "default view stays workstreams-only"
        );

        // The Team lens draws it as the immutable context it is, and the
        // default set still rides along.
        let team = backend.open_with(dir.path(), &SnapshotView::Team).unwrap();
        assert_eq!(team.view, SnapshotView::Team);
        let teammate = team
            .nodes
            .iter()
            .find(|n| n.description == "teammate: new API")
            .expect("teammate branch drawn");
        assert_eq!(teammate.kind, NodeKind::Immutable);
        assert!(
            team.nodes.iter().any(|n| n.id == team.working_copy),
            "own work still drawn"
        );

        // Mine draws only this user's commits — the teammate's stays out.
        let mine = backend.open_with(dir.path(), &SnapshotView::Mine).unwrap();
        assert!(
            !mine.nodes.iter().any(|n| n.description == "teammate: new API"),
            "mine() excludes the teammate's work"
        );
        assert!(
            mine.nodes.iter().any(|n| n.description == "first change"),
            "mine() includes own landed work"
        );
    }

    fn assert_unique_node_ids(snapshot: &RepoSnapshot) {
        let mut seen = HashSet::new();
        for node in &snapshot.nodes {
            assert!(seen.insert(node.id.as_str()), "node id {} drawn twice", node.id);
        }
    }

    /// The commit a node id resolves to, as every backend request sees it.
    fn resolved_commit_id(root: &Path, node_id: &str) -> String {
        let (_, repo) = test_backend().load_repo_at_head(root).unwrap();
        resolve_change_commit(&repo, node_id).unwrap().id().hex()
    }

    /// Amending a pushed branch leaves its remote bookmark on the hidden
    /// pre-rewrite commit, and the Team lens draws both under one change
    /// id. The hidden one keys by commit id, as the CLI addresses it: node
    /// ids stay unique (the graph's keyed rows refuse duplicates, which
    /// blanked the workbench) and each id reads back its own commit.
    #[test]
    fn hidden_remote_targets_key_by_commit_id() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());
        std::fs::write(dir.path().join("feature.txt"), "one\n").unwrap();
        let feature = backend.refresh(dir.path()).unwrap().working_copy;
        backend.describe(dir.path(), &feature, "feature: first cut").unwrap();
        backend.create_bookmark(dir.path(), "feature", &feature).unwrap();
        backend.new_change(dir.path(), &feature).unwrap();
        backend
            .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
            .unwrap();
        backend.describe(dir.path(), &feature, "feature: amended").unwrap();

        let team = backend.open_with(dir.path(), &SnapshotView::Team).unwrap();
        assert_unique_node_ids(&team);
        let amended = node_by_description(&team, "feature: amended");
        let pushed = node_by_description(&team, "feature: first cut");
        assert_eq!(amended.id, feature, "the visible commit keeps its change id");
        assert_eq!(pushed.change_id, feature);
        assert_eq!(pushed.id, pushed.commit_id, "the hidden commit keys by commit id");
        assert!(!pushed.is_divergent, "a hidden copy is not divergence");
        for node in [amended, pushed] {
            assert!(resolved_commit_id(dir.path(), &node.id).starts_with(&node.commit_id));
        }
    }

    /// A trunk commit rewritten locally (how a reconciled concurrent
    /// operation once rebased trunk) leaves a `trunk()` pinned to the
    /// remote on the hidden original while the rewrite is drawn as mutable
    /// work. The default view draws both; they must not collide.
    #[test]
    fn hidden_trunk_target_keys_by_commit_id() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        write_repo_config(
            dir.path(),
            "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
             [revset-aliases]\n'trunk()' = 'main@origin'\n",
        );
        add_bare_origin(dir.path(), bare.path());
        backend
            .push_bookmarks(dir.path(), &["main".into()], None)
            .unwrap();
        {
            let (_write, _workspace, repo) = backend.load_repo_for_write(dir.path()).unwrap();
            let commit = resolve_change_commit(&repo, &first).unwrap();
            let mut tx = repo.start_transaction();
            pollster::block_on(
                tx.repo_mut()
                    .rewrite_commit(&commit)
                    .block_on()
                    .set_description("first change (rewritten)")
                    .write(),
            )
            .unwrap();
            pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
            pollster::block_on(tx.commit("rewrite trunk underneath its remote")).unwrap();
        }

        let snapshot = backend.open(dir.path()).unwrap();
        assert_unique_node_ids(&snapshot);
        let rewritten = node_by_description(&snapshot, "first change (rewritten)");
        let remote = node_by_description(&snapshot, "first change");
        assert_eq!(rewritten.id, first);
        assert_eq!(rewritten.kind, NodeKind::Mutable);
        assert_eq!(remote.id, remote.commit_id);
        assert_eq!(remote.kind, NodeKind::Immutable);
        assert!(resolved_commit_id(dir.path(), &remote.id).starts_with(&remote.commit_id));
    }

    #[test]
    fn bookmarks_report_remote_only_tracked_and_merged() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());
        backend
            .push_bookmarks(dir.path(), &["main".into()], None)
            .unwrap();

        // A local bookmark pointing at trunk itself: its work has landed,
        // so it reads merged — cleanup, not loss. Trunk never does.
        backend.create_bookmark(dir.path(), "landed", &first).unwrap();

        // A branch pushed by plain git that jj never tracked: the refresh
        // imports it as a remote-only, untracked entry.
        let first_commit = {
            let snapshot = backend.open(dir.path()).unwrap();
            snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
        };
        let full_first = git(dir.path(), &["rev-parse", &first_commit]);
        git(
            dir.path(),
            &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/alice-topic")],
        );
        let snapshot = backend.refresh(dir.path()).unwrap();

        let main = snapshot.bookmarks.iter().find(|b| b.name == "main").unwrap();
        assert!(main.is_local && main.tracked && main.is_trunk);
        assert!(!main.is_merged, "trunk itself never reads merged");
        assert_eq!(main.target_description, "first change");
        assert_eq!(main.target_author, "Test User");
        assert!(!main.target_timestamp.is_empty());

        let landed = snapshot.bookmarks.iter().find(|b| b.name == "landed").unwrap();
        assert!(landed.is_local && !landed.tracked);
        assert_eq!(landed.sync, SyncState::LocalOnly);
        assert!(landed.is_merged, "a bookmark on trunk has landed");

        let alice = snapshot
            .bookmarks
            .iter()
            .find(|b| b.name == "alice-topic")
            .expect("remote-only bookmark reported");
        assert!(!alice.is_local && !alice.tracked);
        assert_eq!(alice.remote.as_deref(), Some("origin"));
        assert_eq!(alice.sync, SyncState::RemoteOnly);
        assert!(alice.is_merged, "it points at trunk's commit");
        assert_eq!(alice.target_description, "first change");

        // The working copy's undescribed draft has no bookmark; nothing
        // else invented entries.
        assert_eq!(snapshot.bookmarks.len(), 3);
    }

    /// A local `main` that fell behind `main@origin` keeps the trunk mark
    /// in the bookmark list, on the old commit, while jj's `trunk()` is
    /// the remote's. `trunk_target` names the latter, and each commit
    /// lists the remote bookmarks on it, so the two can be told apart and
    /// a branch that exists only on a remote has a name on its commit.
    #[test]
    fn the_snapshot_tells_a_stale_local_trunk_from_the_remotes() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let upstream = tempfile::tempdir().unwrap();
        let fork = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        write_repo_config(
            root,
            "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
             [revset-aliases]\n'trunk()' = 'main@origin'\n",
        );
        add_bare_origin(root, bare.path());
        add_bare_remote(root, upstream.path(), "upstream");
        add_bare_remote(root, fork.path(), "fork");
        for remote in ["origin", "upstream", "fork"] {
            backend
                .push_bookmarks(root, &["main".into()], Some(remote))
                .unwrap();
        }
        // A branch someone pushed that is no bookmark here.
        let first_commit = {
            let snapshot = backend.open(root).unwrap();
            snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
        };
        let full_first = git(root, &["rev-parse", &first_commit]);
        git(
            root,
            &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/alice-topic")],
        );

        // In step: one commit is trunk under both names. Its remote
        // bookmarks are every remote's, tracked or not, by name, and for
        // one name `origin` first, `upstream` next, then the others; the
        // colocated repository's own `main@git` is not one of them.
        let snapshot = backend.refresh(root).unwrap();
        assert_eq!(snapshot.trunk_target.as_deref(), Some(first.as_str()));
        let trunk = snapshot.nodes.iter().find(|n| n.id == first).unwrap();
        assert_eq!(trunk.bookmarks, ["main"]);
        assert_eq!(
            trunk.remote_bookmarks,
            ["alice-topic@origin", "main@origin", "main@upstream", "main@fork"]
        );
        let wc = snapshot.nodes.iter().find(|n| n.id == snapshot.working_copy).unwrap();
        assert!(wc.remote_bookmarks.is_empty());

        // The remote's main moves on and a fetch brings it; the local
        // main is then moved back to where it was.
        let remote_first = bare_branch(bare.path(), "main").unwrap();
        let landed = bare_commit(bare.path(), "main", &remote_first, "landed on the remote");
        backend.git_fetch(root, Some(&["origin".to_owned()])).unwrap();
        backend.move_bookmark(root, "main", &first).unwrap();

        let snapshot = backend.open(root).unwrap();
        let marked = snapshot.bookmarks.iter().find(|b| b.is_trunk).unwrap();
        assert!(marked.is_local, "the local main is the bookmark marked as trunk");
        assert_eq!(marked.target, first, "and it sits on the old commit");
        let ahead = node_by_description(&snapshot, "landed on the remote");
        assert!(landed.starts_with(&ahead.commit_id));
        assert_eq!(
            snapshot.trunk_target.as_deref(),
            Some(ahead.id.as_str()),
            "trunk() is the remote's commit"
        );
        // Trunk's commit carries trunk's bare name, as before, and the
        // remote bookmark that is really on it.
        assert_eq!(ahead.bookmarks, ["main"]);
        assert_eq!(ahead.remote_bookmarks, ["main@origin"]);
        let behind = snapshot.nodes.iter().find(|n| n.id == first).unwrap();
        assert_eq!(behind.bookmarks, ["main"]);
        assert_eq!(
            behind.remote_bookmarks,
            ["alice-topic@origin", "main@upstream", "main@fork"]
        );
        for node in &snapshot.nodes {
            assert!(
                node.remote_bookmarks.iter().all(|name| !name.ends_with("@git")),
                "{:?}",
                node.remote_bookmarks
            );
        }
    }

    /// The feature branch `feature`, published, with one commit of the
    /// user's on it. Answers that change's id.
    fn published_feature(root: &Path, bare: &Path, backend: &JjBackend) -> String {
        let first = build_colocated_repo(root, backend);
        add_bare_origin(root, bare);
        let files = [("feature.txt", "f\n")];
        let (feature, _) = record_change(root, backend, &first, "feature", &files);
        backend.create_bookmark(root, "feature", &feature).unwrap();
        let names = ["main".to_owned(), "feature".to_owned()];
        backend.push_bookmarks(root, &names, None).unwrap();
        feature
    }

    fn bookmark_named(root: &Path, backend: &JjBackend, name: &str) -> BookmarkState {
        let snapshot = backend.open(root).unwrap();
        snapshot.bookmarks.into_iter().find(|b| b.name == name && b.is_local).unwrap()
    }

    /// A teammate's commit on the shared branch that a fetch brought and
    /// the local bookmark does not have under it: pushing the bookmark
    /// would drop it from the branch, and the snapshot says so whether
    /// the bookmark sits behind that commit or beside it, and whether or
    /// not the view draws the commit.
    #[test]
    fn a_bookmark_says_when_its_remote_holds_a_fetched_commit_it_lacks() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let feature = published_feature(root, bare.path(), &backend);
        let state = || {
            let bookmark = bookmark_named(root, &backend, "feature");
            (bookmark.sync, bookmark.remote_has_unmerged)
        };
        assert_eq!(state(), (SyncState::Synced, false));

        // Their commit arrives, and the tracked bookmark follows it:
        // nothing is missing.
        let published = bare_branch(bare.path(), "feature").unwrap();
        let theirs = bare_commit(bare.path(), "feature", &published, "theirs");
        backend.git_fetch(root, None).unwrap();
        assert_eq!(state(), (SyncState::Synced, false));

        // Moved back here, the bookmark is behind a commit it lacks.
        backend.move_bookmark(root, "feature", &feature).unwrap();
        assert_eq!(state(), (SyncState::Behind, true));
        // A lens that shows only the user's own commits does not draw
        // theirs, and the bookmark says the same.
        let mine_only = backend.open_with(root, &SnapshotView::Mine).unwrap();
        assert!(!mine_only.nodes.iter().any(|n| n.description == "theirs"));
        let bookmark = mine_only.bookmarks.iter().find(|b| b.name == "feature").unwrap();
        assert!(bookmark.remote_has_unmerged);

        // On a commit of the user's own beside theirs, it lacks it still.
        let (mine, _) = record_change(root, &backend, &feature, "mine", &[("mine.txt", "m\n")]);
        backend.move_bookmark(root, "feature", &mine).unwrap();
        assert_eq!(state(), (SyncState::Diverged, true));

        // Rebased onto theirs, the bookmark has it in its history.
        let theirs_id = {
            let (_workspace, repo) = backend.load_repo_at_head(root).unwrap();
            let commit = resolve_change_commit(&repo, &theirs[..12]).unwrap();
            node_id(repo.as_ref(), &commit)
        };
        backend.rebase_change(root, &mine, &theirs_id).unwrap();
        assert_eq!(state(), (SyncState::Ahead, false));
    }

    /// Amending a pushed commit leaves the remote on the version it was
    /// pushed as, which the bookmark's history does not hold. That is not
    /// a commit a push would lose: it is the one the push replaces.
    #[test]
    fn a_pushed_commit_amended_here_is_not_something_the_remote_holds_unmerged() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let feature = published_feature(root, bare.path(), &backend);

        backend.describe(root, &feature, "feature, amended").unwrap();
        let bookmark = bookmark_named(root, &backend, "feature");
        assert_eq!(bookmark.sync, SyncState::Diverged, "the remote is on the old version");
        assert!(!bookmark.remote_has_unmerged);

        // The same with their commit on top when it was amended: the
        // whole of what the remote has was rewritten here.
        backend.push_bookmarks(root, &["feature".into()], None).unwrap();
        let published = bare_branch(bare.path(), "feature").unwrap();
        bare_commit(bare.path(), "feature", &published, "theirs");
        backend.git_fetch(root, None).unwrap();
        backend.describe(root, &feature, "feature, amended twice").unwrap();
        let bookmark = bookmark_named(root, &backend, "feature");
        assert_eq!(bookmark.sync, SyncState::Diverged);
        assert!(!bookmark.remote_has_unmerged);
    }

    #[test]
    fn track_untrack_and_delete_remote_bookmarks() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let first = build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());
        backend
            .push_bookmarks(dir.path(), &["main".into()], None)
            .unwrap();

        // A teammate's branch arrives untracked via plain git + refresh.
        let first_commit = {
            let snapshot = backend.open(dir.path()).unwrap();
            snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
        };
        let full_first = git(dir.path(), &["rev-parse", &first_commit]);
        for branch in ["shared", "bob-old"] {
            git(
                dir.path(),
                &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/{branch}")],
            );
        }
        backend.refresh(dir.path()).unwrap();

        // Track: the entry becomes an ordinary tracked local bookmark.
        let outcome = backend.track_bookmark(dir.path(), "shared", "origin").unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, "Tracking shared@origin");
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "track remote bookmark shared@origin"
        );
        let shared = snapshot.bookmarks.iter().find(|b| b.name == "shared").unwrap();
        assert!(shared.is_local && shared.tracked);
        assert_eq!(shared.sync, SyncState::Synced);

        // Tracking again, or a bookmark that does not exist, refuses.
        let err = backend.track_bookmark(dir.path(), "shared", "origin").unwrap_err();
        assert!(err.to_string().contains("already tracked"), "{err}");
        let err = backend.track_bookmark(dir.path(), "nope", "origin").unwrap_err();
        assert!(err.to_string().contains("no remote bookmark"), "{err}");

        // Untrack: the local bookmark stays, the remote ref reads
        // remote-only again.
        let outcome = backend.untrack_bookmark(dir.path(), "shared", "origin").unwrap();
        assert_eq!(outcome.summary, "Stopped tracking shared@origin");
        let snapshot = backend.open(dir.path()).unwrap();
        let (locals, remotes): (Vec<_>, Vec<_>) = snapshot
            .bookmarks
            .iter()
            .filter(|b| b.name == "shared")
            .partition(|b| b.is_local);
        assert_eq!(locals.len(), 1);
        assert_eq!(locals[0].sync, SyncState::LocalOnly);
        assert!(!locals[0].tracked);
        assert_eq!(remotes.len(), 1);
        assert_eq!(remotes[0].sync, SyncState::RemoteOnly);
        let err = backend.untrack_bookmark(dir.path(), "shared", "origin").unwrap_err();
        assert!(err.to_string().contains("is not tracked"), "{err}");

        // Delete on the remote: works from the untracked state (the CLI
        // dance — track, delete local, push the deletion).
        let outcome = backend
            .delete_remote_bookmark(dir.path(), "shared", "origin")
            .unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, "Deleted shared on origin");
        assert!(bare_branch(bare.path(), "shared").is_none(), "remote branch gone");
        let snapshot = backend.open(dir.path()).unwrap();
        assert!(
            !snapshot.bookmarks.iter().any(|b| b.name == "shared"),
            "no local or remote entry survives"
        );

        // And from the pure remote-only state, with no local bookmark ever.
        backend
            .delete_remote_bookmark(dir.path(), "bob-old", "origin")
            .unwrap();
        assert!(bare_branch(bare.path(), "bob-old").is_none());
        let snapshot = backend.open(dir.path()).unwrap();
        assert!(!snapshot.bookmarks.iter().any(|b| b.name == "bob-old"));
        let err = backend
            .delete_remote_bookmark(dir.path(), "bob-old", "origin")
            .unwrap_err();
        assert!(err.to_string().contains("no remote bookmark"), "{err}");
    }

    #[test]
    fn fetch_resolves_remotes_like_the_cli() {
        let dir = tempfile::tempdir().unwrap();
        let bare_upstream = tempfile::tempdir().unwrap();
        let bare_mirror = tempfile::tempdir().unwrap();
        let backend = test_backend();
        build_colocated_repo(dir.path(), &backend);

        // A sole remote is fetched whatever its name (the CLI's
        // fetch-from-the-only-remote rule).
        add_bare_remote(dir.path(), bare_upstream.path(), "upstream");
        backend
            .push_bookmarks(dir.path(), &["main".into()], Some("upstream"))
            .unwrap();
        let seed = bare_branch(bare_upstream.path(), "main").unwrap();
        bare_commit(bare_upstream.path(), "main", &seed, "upstream: one");
        let outcome = backend.git_fetch(dir.path(), None).unwrap();
        assert_eq!(outcome.summary, "Fetched 1 bookmark update from upstream");
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "fetch from git remote(s) upstream"
        );

        // With several remotes and no `git.fetch`, the CLI falls back to
        // the literal name "origin" — which does not exist here, so there
        // is nothing to fetch from.
        add_bare_remote(dir.path(), bare_mirror.path(), "mirror");
        git(dir.path(), &["push", "--quiet", "mirror", "refs/heads/main:refs/heads/main"]);
        backend.refresh(dir.path()).unwrap();
        let err = backend.git_fetch(dir.path(), None).unwrap_err();
        assert!(err.to_string().contains("no git remotes to fetch from"), "{err}");

        // The `git.fetch` setting picks the defaults instead.
        write_repo_config(
            dir.path(),
            "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
             git.fetch = [\"mirror\"]\n",
        );
        let mirror_main = bare_branch(bare_mirror.path(), "main").unwrap();
        bare_commit(bare_mirror.path(), "main", &mirror_main, "mirror: one");
        let outcome = backend.git_fetch(dir.path(), None).unwrap();
        assert!(outcome.operation_id.is_some());
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "fetch from git remote(s) mirror"
        );

        // An explicit multi-remote fetch runs as one operation, with the
        // remotes named in listing order — not request order (pinned
        // against the CLI, which does the same).
        let up = bare_branch(bare_upstream.path(), "main").unwrap();
        bare_commit(bare_upstream.path(), "main", &up, "upstream: two");
        let mi = bare_branch(bare_mirror.path(), "main").unwrap();
        bare_commit(bare_mirror.path(), "main", &mi, "mirror: two");
        let outcome = backend
            .git_fetch(dir.path(), Some(&["upstream".into(), "mirror".into()]))
            .unwrap();
        assert_eq!(outcome.summary, "Fetched 2 bookmark updates from mirror and upstream");
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "fetch from git remote(s) mirror, upstream"
        );

        // An explicitly-named unknown remote refuses (curated deviation —
        // the CLI warns and continues), recording nothing.
        let err = backend
            .git_fetch(dir.path(), Some(&["upstream".into(), "nosuch".into()]))
            .unwrap_err();
        assert!(err.to_string().contains("no git remote named"), "{err}");
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations[0].id, snapshot.operations[0].id, "refusal recorded nothing");
    }

    /// Writes a commit into a bare repo and publishes it as a PR head ref
    /// (`refs/pull/<N>/head`) with no `refs/heads/*` counterpart — exactly
    /// how GitHub serves a cross-fork PR on the base repository.
    fn bare_pull_ref(bare: &Path, number: u64, parent: &str, message: &str) -> String {
        let tree = git(bare, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
        let commit = git(
            bare,
            &[
                "-c",
                "user.name=Contributor",
                "-c",
                "user.email=contributor@example.com",
                "commit-tree",
                &tree,
                "-p",
                parent,
                "-m",
                message,
            ],
        );
        git(
            bare,
            &["update-ref", &format!("refs/pull/{number}/head"), &commit],
        );
        commit
    }

    #[test]
    fn fetch_pr_head_creates_a_review_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        build_colocated_repo(dir.path(), &backend);
        add_bare_origin(dir.path(), bare.path());
        backend
            .push_bookmarks(dir.path(), &["main".into()], None)
            .unwrap();

        // The "PR": a contributor's commit the base repo serves only
        // through refs/pull/7/head — jj alone cannot fetch it
        // (jj-vcs/jj#4388), which is the whole point of this method.
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        let pr_commit = bare_pull_ref(bare.path(), 7, &main_commit, "contributor: fix the thing");

        let outcome = backend
            .fetch_pr_head(dir.path(), "origin", 7, "pr/7")
            .unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, "Fetched PR #7 into pr/7");
        let target = outcome.target_change.expect("selection follows the PR head");

        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(
            snapshot.operations[0].description,
            "fetch pull request #7 into bookmark pr/7"
        );
        let bookmark = snapshot
            .bookmarks
            .iter()
            .find(|b| b.name == "pr/7")
            .expect("review bookmark exists");
        assert!(bookmark.is_local);
        assert_eq!(bookmark.sync, SyncState::LocalOnly, "tracks nothing remote");
        assert_eq!(bookmark.target, target);
        let node = snapshot
            .nodes
            .iter()
            .find(|n| n.id == target)
            .expect("the PR head is drawn");
        assert_eq!(node.description, "contributor: fix the thing");
        assert!(pr_commit.starts_with(&node.commit_id));

        // A taken bookmark name refuses before anything runs.
        let err = backend
            .fetch_pr_head(dir.path(), "origin", 7, "pr/7")
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        // An unknown remote is a stale plan, refused like git_fetch's.
        let err = backend
            .fetch_pr_head(dir.path(), "nosuch", 7, "pr/7-again")
            .unwrap_err();
        assert!(err.to_string().contains("no git remote named"), "{err}");

        // A PR the remote does not serve gets a plain story, and the
        // refusal records nothing.
        let before = backend.open(dir.path()).unwrap();
        let err = backend
            .fetch_pr_head(dir.path(), "origin", 99, "pr/99")
            .unwrap_err();
        assert!(err.to_string().contains("no pull request #99"), "{err}");
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations[0].id, before.operations[0].id);
    }

    #[test]
    fn trunk_text_file_reads_docs_from_the_trunk_tree() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        build_colocated_repo(dir.path(), &backend);

        // Put a PR template (and a root-level decoy) on the change trunk
        // points at: write the files, snapshot them into the working copy,
        // and move main there.
        std::fs::create_dir_all(dir.path().join(".github")).unwrap();
        std::fs::write(
            dir.path().join(".github/PULL_REQUEST_TEMPLATE.md"),
            "## Checklist\n- [ ] tests\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("PULL_REQUEST_TEMPLATE.md"), "root decoy\n").unwrap();
        let wc = backend.refresh(dir.path()).unwrap().working_copy;
        backend
            .move_bookmark(dir.path(), "main", &wc)
            .unwrap();

        // The first candidate that exists wins — candidate order is the
        // caller's precedence.
        let found = backend
            .trunk_text_file(
                dir.path(),
                &[
                    ".github/PULL_REQUEST_TEMPLATE.md".to_owned(),
                    "PULL_REQUEST_TEMPLATE.md".to_owned(),
                ],
            )
            .unwrap()
            .expect("template found on trunk");
        assert_eq!(found.0, ".github/PULL_REQUEST_TEMPLATE.md");
        assert_eq!(found.1, "## Checklist\n- [ ] tests\n");

        // Missing candidates skip to the next; all-missing answers None.
        let found = backend
            .trunk_text_file(
                dir.path(),
                &[
                    "docs/PULL_REQUEST_TEMPLATE.md".to_owned(),
                    "PULL_REQUEST_TEMPLATE.md".to_owned(),
                ],
            )
            .unwrap()
            .expect("the root file answers when .github is not asked for");
        assert_eq!(found.0, "PULL_REQUEST_TEMPLATE.md");
        assert_eq!(
            backend
                .trunk_text_file(dir.path(), &["nope.md".to_owned()])
                .unwrap(),
            None
        );
    }

    /// Records one described change on top of `parent` that writes
    /// `files`, and answers its node id and commit id. The working copy
    /// ends up on a fresh change above it.
    fn record_change(
        root: &Path,
        backend: &JjBackend,
        parent: &str,
        description: &str,
        files: &[(&str, &str)],
    ) -> (String, String) {
        backend.new_change(root, parent).unwrap();
        for (name, text) in files {
            std::fs::write(root.join(name), text).unwrap();
        }
        let id = backend.refresh(root).unwrap().working_copy;
        backend.describe(root, &id, description).unwrap();
        backend.new_change(root, &id).unwrap();
        let snapshot = backend.open(root).unwrap();
        let commit = snapshot.nodes.iter().find(|n| n.id == id).unwrap().commit_id.clone();
        (id, commit)
    }

    #[test]
    fn landed_check_asks_whether_a_trunk_commit_holds_the_changes() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);

        // A stack of two on trunk: `a` rewrites file.txt's only line and
        // adds a.txt, `b` rewrites the same line again and adds b.txt.
        let (a, a_commit) =
            record_change(root, &backend, &first, "a", &[("file.txt", "two\n"), ("a.txt", "a\n")]);
        let (b, b_commit) =
            record_change(root, &backend, &a, "b", &[("file.txt", "three\n"), ("b.txt", "b\n")]);

        // Nothing has landed: a commit that is not on trunk is elsewhere,
        // one this repository has never seen is unfetched.
        assert_eq!(
            backend.landed_check(root, "origin", "main", &a_commit, &a_commit, &a, &a).unwrap(),
            LandedCheck::Elsewhere
        );
        assert_eq!(
            backend
                .landed_check(root, "origin", "main", "0123456789abcdef0123456789abcdef01234567", &a_commit, &a, &a)
                .unwrap(),
            LandedCheck::Unfetched
        );

        // Trunk gains someone else's commit, then a commit that carries
        // only half of `a`: the line, without a.txt. The loss is named.
        let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
        let (lossy, lossy_commit) =
            record_change(root, &backend, &other, "a (#1)", &[("file.txt", "two\n")]);
        backend.move_bookmark(root, "main", &lossy).unwrap();
        assert_eq!(
            backend.landed_check(root, "origin", "main", &lossy_commit, &a_commit, &a, &a).unwrap(),
            LandedCheck::Missing { paths: vec!["a.txt".to_owned()], more: 0 }
        );

        // A squash of all of `a`, as GitHub makes one: a new commit with
        // `a`'s content on a trunk that moved underneath it. It holds `a`
        // and does not hold `b`: both of b's paths would still change.
        let (squash, squash_commit) =
            record_change(root, &backend, &lossy, "a (#2)", &[("a.txt", "a\n")]);
        backend.move_bookmark(root, "main", &squash).unwrap();
        assert_eq!(
            backend.landed_check(root, "origin", "main", &squash_commit, &a_commit, &a, &a).unwrap(),
            LandedCheck::Landed
        );
        let b_missing = LandedCheck::Missing {
            paths: vec!["b.txt".to_owned(), "file.txt".to_owned()],
            more: 0,
        };
        assert_eq!(
            backend.landed_check(root, "origin", "main", &squash_commit, &b_commit, &b, &b).unwrap(),
            b_missing
        );
        // The run `a..=b` as one question: `a` is there, `b` is not.
        assert_eq!(
            backend.landed_check(root, "origin", "main", &squash_commit, &b_commit, &a, &b).unwrap(),
            b_missing
        );

        // A later trunk commit that rewrites the same line does not turn
        // the landing into a missing one: the question is about the
        // landing commit, not about trunk's tip.
        let (later, _) =
            record_change(root, &backend, &squash, "later", &[("file.txt", "rewritten\n")]);
        backend.move_bookmark(root, "main", &later).unwrap();
        assert_eq!(
            backend.landed_check(root, "origin", "main", &squash_commit, &a_commit, &a, &a).unwrap(),
            LandedCheck::Landed
        );
        // Asked about the earlier, lossy commit: it does not hold `a`,
        // and trunk's tip no longer does either (the line was rewritten),
        // so the loss stands.
        assert_eq!(
            backend.landed_check(root, "origin", "main", &lossy_commit, &a_commit, &a, &a).unwrap(),
            LandedCheck::Missing { paths: vec!["a.txt".to_owned()], more: 0 }
        );
    }

    #[test]
    fn landed_check_finds_changes_that_reached_trunk_another_way() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        // `b` sits on `a`. Its pull request merged into a's branch, as the
        // commit `into_a` (never on trunk); then a's branch landed whole,
        // as one squash holding both.
        let (a, _) = record_change(root, &backend, &first, "a", &[("a.txt", "a\n")]);
        let (b, b_commit) = record_change(root, &backend, &a, "b", &[("b.txt", "b\n")]);
        let (_, into_a) = record_change(root, &backend, &a, "b (#2)", &[("b.txt", "b\n")]);

        // Before anything landed, b's merge is elsewhere and that is all.
        assert_eq!(
            backend.landed_check(root, "origin", "main", &into_a, &b_commit, &b, &b).unwrap(),
            LandedCheck::Elsewhere
        );

        let (squash, _) = record_change(
            root,
            &backend,
            &first,
            "a (#1)",
            &[("a.txt", "a\n"), ("b.txt", "b\n")],
        );
        backend.move_bookmark(root, "main", &squash).unwrap();
        // The commit GitHub names for b's merge is still not on trunk, but
        // trunk holds b's changes: they arrived inside a's squash.
        assert_eq!(
            backend.landed_check(root, "origin", "main", &into_a, &b_commit, &b, &b).unwrap(),
            LandedCheck::Held
        );
    }

    /// A segment whose bottom change is a merge: the branch it merges in
    /// is part of what its pull request carries, so the diff is measured
    /// from the commit below it in the stack (its first parent), never
    /// from all its parents merged.
    #[test]
    fn landed_check_measures_a_merge_from_the_commit_below_it() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        // `topic` merges a side branch (which adds side.txt) into a branch
        // at trunk. Its pull request was "merged" at its own head, into
        // some integration branch: never on trunk.
        let (topic, landing) = {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let base = resolve_change_commit(&repo, &first).unwrap();
            let store = repo.store().clone();
            let with_side = file_tree(&store, &[("file.txt", "one\n"), ("side.txt", "side\n")]);
            let mut tx = repo.start_transaction();
            let side =
                write_commit_with_tree(&mut tx, vec![base.id().clone()], "side", with_side.clone());
            let topic = write_commit_with_tree(
                &mut tx,
                vec![base.id().clone(), side.id().clone()],
                "topic: merge side",
                with_side.clone(),
            );
            // The same content landed properly, as a squash on trunk,
            // kept aside until the bookmark moves to it.
            let landing = write_commit_with_tree(
                &mut tx,
                vec![base.id().clone()],
                "topic (#1)",
                with_side,
            );
            pollster::block_on(tx.commit("a merge and its squash")).unwrap();
            (topic.id().hex(), landing.id().hex())
        };

        // Trunk has no side.txt, and the pull request's merge is off
        // trunk: the changes have not landed.
        assert_eq!(
            backend.landed_check(root, "origin", "main", &topic, &topic, &topic, &topic).unwrap(),
            LandedCheck::Elsewhere
        );
        // Asked about a trunk commit that lacks the file, the loss is named.
        let first_commit = {
            let snapshot = backend.open(root).unwrap();
            snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
        };
        assert_eq!(
            backend.landed_check(root, "origin", "main", &first_commit, &topic, &topic, &topic).unwrap(),
            LandedCheck::Missing { paths: vec!["side.txt".to_owned()], more: 0 }
        );
        // Once the squash is trunk, it holds the merge's content.
        backend.move_bookmark(root, "main", &landing).unwrap();
        assert_eq!(
            backend.landed_check(root, "origin", "main", &landing, &topic, &topic, &topic).unwrap(),
            LandedCheck::Landed
        );
    }

    /// A branch name can outlive its pull request. The earlier pull
    /// request's merge vouches for the commits it was merged from and for
    /// nothing else: new work under the same name is judged by trunk's
    /// tip, even when the old merge happens to contain the same patch
    /// (it was reverted since).
    #[test]
    fn landed_check_asks_trunks_tip_when_the_pull_request_had_another_head() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        // The flag goes on in a pull request that lands as a squash, and
        // is turned off again on trunk.
        let (old, old_commit) =
            record_change(root, &backend, &first, "flag on", &[("file.txt", "on\n")]);
        let (squash, squash_commit) =
            record_change(root, &backend, &first, "flag on (#1)", &[("file.txt", "on\n")]);
        let (revert, _) =
            record_change(root, &backend, &squash, "revert", &[("file.txt", "one\n")]);
        backend.move_bookmark(root, "main", &revert).unwrap();
        // The pull request's own change did land, revert or no revert.
        assert_eq!(
            backend.landed_check(root, "origin", "main", &squash_commit, &old_commit, &old, &old).unwrap(),
            LandedCheck::Landed
        );

        // A fresh change turns the flag on again, under the old branch
        // name. The old merge holds the very same patch, and it says
        // nothing about this change: trunk's tip has the flag off.
        let (again, again_commit) =
            record_change(root, &backend, &revert, "flag on again", &[("file.txt", "on\n")]);
        assert_eq!(
            backend.landed_check(root, "origin", "main", &squash_commit, &old_commit, &again, &again).unwrap(),
            LandedCheck::Missing { paths: vec!["file.txt".to_owned()], more: 0 }
        );
        // The same holds when the forge names a head this repository has
        // never seen.
        assert_eq!(
            backend
                .landed_check(
                    root, "origin", "main",
                    &squash_commit,
                    "0123456789abcdef0123456789abcdef01234567",
                    &again,
                    &again,
                )
                .unwrap(),
            LandedCheck::Missing { paths: vec!["file.txt".to_owned()], more: 0 }
        );
        // When trunk's tip does hold it, a pull request with another head
        // is no obstacle: a change reworded after it merged still counts.
        let (relanded, _) =
            record_change(root, &backend, &revert, "flag on again (#2)", &[("file.txt", "on\n")]);
        backend.move_bookmark(root, "main", &relanded).unwrap();
        assert_eq!(
            backend.landed_check(root, "origin", "main", &squash_commit, &old_commit, &again, &again).unwrap(),
            LandedCheck::Held
        );
        let _ = again_commit;
    }

    /// Commits that are part of trunk's history are judged where they
    /// entered it. A merge commit that kept their content landed them,
    /// whatever commit the forge names; a merge that took the branch in
    /// and kept none of its content did not (GitHub marks that pull
    /// request merged all the same, and names the merge).
    #[test]
    fn landed_check_asks_the_commit_where_a_branch_entered_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (topic, topic_commit) =
            record_change(root, &backend, &first, "topic", &[("topic.txt", "t\n")]);
        let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
        // Two merges of the topic into trunk's line: one keeps its file,
        // one keeps trunk's content only (`git merge -s ours`).
        let merge_of = |files: &[(&str, &str)], description: &str| {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let line = resolve_change_commit(&repo, &other).unwrap();
            let head = resolve_change_commit(&repo, &topic).unwrap();
            let store = repo.store().clone();
            let tree = file_tree(&store, files);
            let mut tx = repo.start_transaction();
            let merge = write_commit_with_tree(
                &mut tx,
                vec![line.id().clone(), head.id().clone()],
                description,
                tree,
            );
            pollster::block_on(tx.commit("a merge commit")).unwrap();
            merge.id().hex()
        };
        let kept = merge_of(
            &[("file.txt", "one\n"), ("other.txt", "o\n"), ("topic.txt", "t\n")],
            "Merge pull request #1",
        );
        let dropped = merge_of(
            &[("file.txt", "one\n"), ("other.txt", "o\n")],
            "Merge topic, keeping ours",
        );
        let unknown = "0123456789abcdef0123456789abcdef01234567";
        let check = |landing: &str| {
            backend
                .landed_check(root, "origin", "main", landing, &topic_commit, &topic_commit, &topic_commit)
                .unwrap()
        };
        // Not on trunk yet.
        assert_eq!(check(&kept), LandedCheck::Elsewhere);

        // The merge that kept the file: landed, also when the commit the
        // forge names has not been seen here, and also when it names the
        // pull request's own head.
        backend.move_bookmark(root, "main", &kept).unwrap();
        for landing in [kept.as_str(), unknown, topic_commit.as_str()] {
            assert_eq!(check(landing), LandedCheck::Landed, "{landing}");
        }
        // A later commit on trunk that removes the file again does not
        // undo that: the question is about the merge.
        backend.new_change(root, &kept).unwrap();
        std::fs::remove_file(root.join("topic.txt")).unwrap();
        let removal = backend.refresh(root).unwrap().working_copy;
        backend.describe(root, &removal, "remove topic.txt again").unwrap();
        backend.new_change(root, &removal).unwrap();
        backend.move_bookmark(root, "main", &removal).unwrap();
        assert_eq!(check(&kept), LandedCheck::Landed);

        // The merge that dropped it: the commits are in trunk's history
        // and the file is not on trunk. Whatever the forge names.
        backend.move_bookmark(root, "main", &dropped).unwrap();
        for landing in [dropped.as_str(), unknown, topic_commit.as_str()] {
            assert_eq!(
                check(landing),
                LandedCheck::Missing { paths: vec!["topic.txt".to_owned()], more: 0 },
                "{landing}"
            );
        }
        // Trunk moved straight onto the branch (a push of trunk to the
        // topic): the commit entered trunk as itself.
        backend.move_bookmark(root, "main", &topic).unwrap();
        assert_eq!(check(&topic_commit), LandedCheck::Landed);
    }

    /// After a landing the rest of a stack is rebuilt on trunk as the
    /// remote has it after the fetch. The local bookmark of the same name
    /// can be ahead of it with commits nobody pushed, and is the one the
    /// snapshot marks as trunk.
    #[test]
    fn rebase_onto_trunk_follows_the_remote_past_an_unpushed_local_bookmark() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        write_repo_config(
            root,
            "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
             [revset-aliases]\n'trunk()' = 'main@origin'\n",
        );
        add_bare_origin(root, bare.path());
        backend.push_bookmarks(root, &["main".into()], None).unwrap();

        // A change waiting to land, and work committed on the local main
        // that was never pushed.
        let (topic, _) = record_change(root, &backend, &first, "topic", &[("topic.txt", "t\n")]);
        let (unpushed, _) =
            record_change(root, &backend, &first, "unpushed", &[("local.txt", "l\n")]);
        backend.move_bookmark(root, "main", &unpushed).unwrap();
        // The remote's main moves on, and a fetch brings it.
        let remote_first = bare_branch(bare.path(), "main").unwrap();
        let landed = bare_commit(bare.path(), "main", &remote_first, "landed on the remote");
        backend.git_fetch(root, None).unwrap();

        let snapshot = backend.open(root).unwrap();
        let marked = snapshot.bookmarks.iter().find(|b| b.is_trunk).unwrap();
        assert!(marked.is_local, "the local main is the bookmark marked as trunk");
        assert_eq!(marked.target, unpushed, "and it still sits on the unpushed commit");

        backend.rebase_onto_trunk(root, "origin", "main", &topic, &[]).unwrap();
        let snapshot = backend.open(root).unwrap();
        let moved = snapshot.nodes.iter().find(|n| n.id == topic).unwrap();
        let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
        assert_eq!(parent.description, "landed on the remote");
        assert!(landed.starts_with(&parent.commit_id));
        // Already there: nothing more is recorded.
        assert!(backend
            .rebase_onto_trunk(root, "origin", "main", &topic, &[])
            .unwrap()
            .operation_id
            .is_none());
    }

    /// With no `trunk()` of the user's own, Jiji's default takes the
    /// latest of the remote's main and the local one. A commit made on
    /// the local main after the last fetch is then `trunk()`, and it is
    /// not what a pull request lands on. Landing goes by the remote's
    /// branch: for the check and for the rebase.
    #[test]
    fn landing_goes_by_the_remotes_trunk_when_the_default_trunk_is_a_local_commit() {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        backend.push_bookmarks(root, &["main".into()], None).unwrap();
        let (lower, lower_commit) =
            record_change(root, &backend, &first, "lower", &[("lower.txt", "l\n")]);
        let (upper, _) = record_change(root, &backend, &lower, "upper", &[("upper.txt", "u\n")]);

        // The lower change's pull request is squashed on the remote, and
        // a fetch brings the squash; the local main follows it.
        let squash = {
            // `lower` sits directly on trunk, so its tree is the squash's.
            // The bare repository needs that tree before it can commit it.
            let lower_tree = git(root, &["rev-parse", &format!("{lower_commit}^{{tree}}")]);
            let scratch = format!("{lower_commit}:refs/heads/scratch-lower");
            git(root, &["push", "--quiet", bare.path().to_str().unwrap(), &scratch]);
            let parent = bare_branch(bare.path(), "main").unwrap();
            let commit = git(
                bare.path(),
                &[
                    "-c",
                    "user.name=Upstream",
                    "-c",
                    "user.email=upstream@example.com",
                    "commit-tree",
                    &lower_tree,
                    "-p",
                    &parent,
                    "-m",
                    "lower (#1)",
                ],
            );
            git(bare.path(), &["update-ref", "refs/heads/main", &commit]);
            git(bare.path(), &["update-ref", "-d", "refs/heads/scratch-lower"]);
            commit
        };
        backend.git_fetch(root, None).unwrap();
        // Then a commit on the local main, not pushed. It is newer than
        // the squash, so the default `trunk()` now names it.
        let squash_node = {
            let snapshot = backend.open(root).unwrap();
            snapshot.nodes.iter().find(|n| squash.starts_with(&n.commit_id)).unwrap().id.clone()
        };
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let (unpushed, _) = record_change(
            root,
            &backend,
            &squash_node,
            "unpushed",
            &[("unpublished.txt", "x\n")],
        );
        backend.move_bookmark(root, "main", &unpushed).unwrap();
        let snapshot = backend.open(root).unwrap();
        let unpushed_node = snapshot.nodes.iter().find(|n| n.id == unpushed).unwrap();
        assert_eq!(
            unpushed_node.kind,
            NodeKind::Immutable,
            "the default trunk() has moved onto the unpushed commit"
        );

        // The check judges the squash against the remote's main.
        assert_eq!(
            backend
                .landed_check(root, "origin", "main", &squash, &lower_commit, &lower, &lower)
                .unwrap(),
            LandedCheck::Landed
        );
        // And the rest of the stack goes onto the squash, not onto the
        // unpushed commit.
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        let snapshot = backend.open(root).unwrap();
        let moved = snapshot.nodes.iter().find(|n| n.id == upper).unwrap();
        let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
        assert!(squash.starts_with(&parent.commit_id), "{}", parent.description);
        // Its tree has nothing of the unpushed commit.
        let tree = git(root, &["ls-tree", "-r", "--name-only", &resolved_commit_id(root, &upper)]);
        assert!(tree.contains("upper.txt") && tree.contains("lower.txt"), "{tree}");
        assert!(!tree.contains("unpublished.txt"), "{tree}");

        // A fetch can also change which branch `trunk()` names. The
        // default alias takes the latest of `main`, `master` and `trunk`:
        // someone moves `master` ahead of `main` on the remote.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let squash_tree = git(bare.path(), &["rev-parse", &format!("{squash}^{{tree}}")]);
        let legacy = git(
            bare.path(),
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &squash_tree,
                "-p",
                &squash,
                "-m",
                "legacy",
            ],
        );
        git(bare.path(), &["update-ref", "refs/heads/master", &legacy]);
        backend.git_fetch(root, None).unwrap();
        assert_eq!(
            backend.open(root).unwrap().trunk_bookmark,
            "master",
            "trunk() names the other branch now"
        );
        // A landing that was planned for `main` stays on `main`: the
        // stack is where it should be, and is not moved onto `master`.
        backend.rebase_onto_trunk(root, "origin", "main", &upper, &[]).unwrap();
        let snapshot = backend.open(root).unwrap();
        let moved = snapshot.nodes.iter().find(|n| n.id == upper).unwrap();
        let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
        assert!(squash.starts_with(&parent.commit_id), "{}", parent.description);

        // And a branch the remote does not have is refused, not replaced
        // by a local bookmark of that name.
        backend.create_bookmark(root, "develop", &upper).unwrap();
        let err = backend
            .landed_check(root, "origin", "develop", &squash, &lower_commit, &lower, &lower)
            .unwrap_err();
        assert!(err.to_string().contains("from origin here to land on"), "{err}");
        let err = backend
            .rebase_onto_trunk(root, "origin", "develop", &upper, &[])
            .unwrap_err();
        assert!(err.to_string().contains("from origin here to land on"), "{err}");
    }

    /// A change that merges a side branch in keeps that branch when the
    /// stack moves onto trunk. Only the parent that landed is replaced:
    /// with the destination as its one parent, the change would lose
    /// everything the side branch brings.
    #[test]
    fn rebase_onto_trunk_keeps_the_other_parent_of_a_merge() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        // `lower` lands as a squash. `upper` sits on it and merges `side`.
        let (lower, lower_commit) =
            record_change(root, &backend, &first, "lower", &[("lower.txt", "l\n")]);
        let (side, _) = record_change(root, &backend, &first, "side", &[("side.txt", "s\n")]);
        let upper = {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let below = resolve_change_commit(&repo, &lower).unwrap();
            let other = resolve_change_commit(&repo, &side).unwrap();
            let store = repo.store().clone();
            let tree = file_tree(
                &store,
                &[("file.txt", "one\n"), ("lower.txt", "l\n"), ("side.txt", "s\n"), ("upper.txt", "u\n")],
            );
            let mut tx = repo.start_transaction();
            let upper = write_commit_with_tree(
                &mut tx,
                vec![below.id().clone(), other.id().clone()],
                "upper: merge side",
                tree,
            );
            pollster::block_on(tx.commit("a merge on the stack")).unwrap();
            upper.id().hex()
        };
        let (squash, _) =
            record_change(root, &backend, &first, "lower (#1)", &[("lower.txt", "l\n")]);
        backend.move_bookmark(root, "main", &squash).unwrap();

        let files_of = |commit: &str| {
            let mut files: Vec<String> = git(root, &["ls-tree", "-r", "--name-only", commit])
                .lines()
                .map(str::to_owned)
                .collect();
            files.sort();
            files
        };
        // What landing the original tip would put on trunk.
        let expected = vec!["file.txt", "lower.txt", "side.txt", "upper.txt"];
        assert_eq!(files_of(&upper), expected);

        let outcome = backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap();
        let moved = outcome.target_change.unwrap();
        let snapshot = backend.open(root).unwrap();
        let node = snapshot.nodes.iter().find(|n| n.id == moved).unwrap();
        assert_eq!(node.parents, vec![squash.clone(), side.clone()], "trunk, and the side branch");
        let rebased = resolved_commit_id(root, &moved);
        assert_eq!(files_of(&rebased), expected);
        // Trunk is the squash of what was under the tip and nothing else,
        // so the rebased change has the very tree the tip had: landing it
        // leaves trunk as landing the tip would have.
        let tree_of = |commit: &str| git(root, &["rev-parse", &format!("{commit}^{{tree}}")]);
        assert_eq!(tree_of(&rebased), tree_of(&upper));

        // A change none of whose parents landed is left where it is.
        let (loose, _) = record_change(root, &backend, &side, "loose", &[("loose.txt", "x\n")]);
        let outcome = backend
            .rebase_onto_trunk(root, "origin", "main", &loose, std::slice::from_ref(&lower_commit))
            .unwrap();
        assert!(outcome.operation_id.is_none());
        assert!(outcome.summary.contains("left where it is"), "{}", outcome.summary);
    }

    /// "Update branch" on GitHub adds a merge of trunk to a pull request's
    /// branch, and the pull request is then merged there. A Land planned
    /// from the commit that was here checks that commit, sweeps it, and
    /// leaves the bookmark, which the fetch moved onto GitHub's merge. A
    /// second Land plans from what is left and finishes: this pins the
    /// two answers that makes true.
    #[test]
    fn a_branch_updated_on_github_before_its_merge_is_cleaned_up_in_two_lands() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (topic, topic_commit) =
            record_change(root, &backend, &first, "topic", &[("topic.txt", "t\n")]);
        backend.create_bookmark(root, "topic", &topic).unwrap();
        let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
        backend.move_bookmark(root, "main", &other).unwrap();
        // GitHub's "Update branch": a merge of main into the topic.
        let updated = {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let head = resolve_change_commit(&repo, &topic).unwrap();
            let trunk = resolve_change_commit(&repo, &other).unwrap();
            let store = repo.store().clone();
            let tree = file_tree(
                &store,
                &[("file.txt", "one\n"), ("other.txt", "o\n"), ("topic.txt", "t\n")],
            );
            let mut tx = repo.start_transaction();
            let merge = write_commit_with_tree(
                &mut tx,
                vec![head.id().clone(), trunk.id().clone()],
                "Merge branch 'main' into topic",
                tree,
            );
            pollster::block_on(tx.commit("update branch")).unwrap();
            merge.id().hex()
        };
        // GitHub squashes that head onto main, and the fetch moves the
        // bookmark to it.
        let (squash, squash_commit) =
            record_change(root, &backend, &other, "topic (#1)", &[("topic.txt", "t\n")]);
        backend.move_bookmark(root, "main", &squash).unwrap();
        backend.move_bookmark(root, "topic", &updated).unwrap();

        // First Land: planned from the topic's own commit. The pull
        // request had another head, so trunk's tip vouches for it.
        assert_eq!(
            backend
                .landed_check(root, "origin", "main", &squash_commit, &updated, &topic_commit, &topic_commit)
                .unwrap(),
            LandedCheck::Held
        );
        // The bookmark is no longer there, so it stays; the checked
        // commit is abandoned, which rewrites the merge above it.
        assert!(backend.delete_bookmark_at(root, "topic", &topic_commit).is_err());
        backend.abandon_changes(root, &[topic_commit]).unwrap();

        // Second Land: the stack under "topic" is what is left of the
        // merge, and trunk holds all of it.
        let snapshot = backend.open(root).unwrap();
        let bookmark = snapshot.bookmarks.iter().find(|b| b.name == "topic").unwrap();
        let left = snapshot.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
        assert_eq!(left.kind, NodeKind::Mutable);
        let left_commit = left.commit_id.clone();
        assert_eq!(
            backend
                .landed_check(root, "origin", "main", &squash_commit, &updated, &left_commit, &left_commit)
                .unwrap(),
            LandedCheck::Held
        );
        backend.delete_bookmark_at(root, "topic", &left_commit).unwrap();
        backend.abandon_changes(root, &[left_commit]).unwrap();
        let snapshot = backend.open(root).unwrap();
        assert!(!snapshot.bookmarks.iter().any(|b| b.name == "topic"));
        assert!(
            snapshot
                .nodes
                .iter()
                .all(|n| n.kind != NodeKind::Mutable || n.description.is_empty()),
            "nothing of the topic is left"
        );
    }

    /// A pull request of two commits, taken into trunk by a merge that
    /// keeps the second commit's file and drops the first one's change. A
    /// caller that has only the pull request's head (a landed bookmark
    /// found again, with nothing mutable left to walk) names that one
    /// commit as the whole span. The merge is asked about everything it
    /// brought in all the same.
    #[test]
    fn landed_check_asks_a_merge_about_the_whole_branch_it_brought_in() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (flag, _) = record_change(root, &backend, &first, "topic: flag on", &[("flag.txt", "on\n")]);
        let (topic, head) = record_change(root, &backend, &flag, "topic: a file", &[("new.txt", "n\n")]);
        let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
        let merge_of = |files: &[(&str, &str)], description: &str| {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let line = resolve_change_commit(&repo, &other).unwrap();
            let branch = resolve_change_commit(&repo, &topic).unwrap();
            let store = repo.store().clone();
            let tree = file_tree(&store, files);
            let mut tx = repo.start_transaction();
            let merge = write_commit_with_tree(
                &mut tx,
                vec![line.id().clone(), branch.id().clone()],
                description,
                tree,
            );
            pollster::block_on(tx.commit("a merge commit")).unwrap();
            merge.id().hex()
        };
        let partial = merge_of(
            &[("file.txt", "one\n"), ("new.txt", "n\n"), ("other.txt", "o\n")],
            "Merge topic, without its flag",
        );
        let whole = merge_of(
            &[("file.txt", "one\n"), ("flag.txt", "on\n"), ("new.txt", "n\n"), ("other.txt", "o\n")],
            "Merge pull request #1",
        );
        // Head, head, head: all a caller without the commits can say.
        let by_head = |landing: &str| {
            backend.landed_check(root, "origin", "main", landing, &head, &head, &head).unwrap()
        };
        backend.move_bookmark(root, "main", &partial).unwrap();
        assert_eq!(
            by_head(&partial),
            LandedCheck::Missing { paths: vec!["flag.txt".to_owned()], more: 0 }
        );
        backend.move_bookmark(root, "main", &whole).unwrap();
        assert_eq!(by_head(&whole), LandedCheck::Landed);
    }

    /// Seen on GitHub. A flag is off. The lower pull request turns it on,
    /// the upper one turns it off again, and trunk turns it on by itself.
    /// The tip, merged in one go, leaves trunk's "on" alone: the stack as
    /// a whole does not touch the flag. One pull request at a time, the
    /// lower one merges cleanly (trunk already has its change) and the
    /// upper one then turns the flag off. Both ways are computed and
    /// compared before anything merges.
    #[test]
    fn landing_one_at_a_time_is_compared_with_landing_the_tip() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (base, _) = record_change(root, &backend, &first, "flag off", &[("flag.txt", "off\n")]);
        backend.move_bookmark(root, "main", &base).unwrap();
        let (lower, lower_commit) = record_change(
            root,
            &backend,
            &base,
            "lower: flag on",
            &[("flag.txt", "on\n"), ("lower.txt", "l\n")],
        );
        let (_, upper_commit) = record_change(
            root,
            &backend,
            &lower,
            "upper: flag off again",
            &[("flag.txt", "off\n"), ("upper.txt", "u\n")],
        );
        let (flag_on, _) =
            record_change(root, &backend, &base, "someone turns the flag on", &[("flag.txt", "on\n")]);
        let (elsewhere, _) =
            record_change(root, &backend, &base, "someone adds a file", &[("other.txt", "o\n")]);
        let two_pull_requests = || {
            backend
                .lands_as_tip(root, "origin", "main", &lower_commit, &lower_commit, &upper_commit)
                .unwrap()
        };

        // Trunk where the stack was based: nothing to compare.
        assert_eq!(two_pull_requests(), TipCheck::Same);
        // Trunk moved somewhere the stack does not go: both ways agree.
        backend.move_bookmark(root, "main", &elsewhere).unwrap();
        assert_eq!(two_pull_requests(), TipCheck::Same);
        // Trunk made the lower pull request's change itself.
        backend.move_bookmark(root, "main", &flag_on).unwrap();
        assert_eq!(
            two_pull_requests(),
            TipCheck::Differs { paths: vec!["flag.txt".to_owned()], more: 0 }
        );
        // The same two commits as one pull request are the tip, merged in
        // one piece: there is nothing to differ from.
        assert_eq!(
            backend
                .lands_as_tip(root, "origin", "main", &lower_commit, &upper_commit, &upper_commit)
                .unwrap(),
            TipCheck::Same
        );
        // A stack that does not sit on trunk's history is not judged.
        assert_eq!(
            backend
                .lands_as_tip(root, "origin", "main", &upper_commit, &upper_commit, &upper_commit)
                .unwrap(),
            TipCheck::Unknown
        );
    }

    /// The same comparison once the bottom of a stack has landed, which
    /// is when what is left gets rebased onto trunk one change at a time.
    /// A squash leaves the landed commits here, off trunk's history, with
    /// the rest of the stack on them: that base counts when trunk holds
    /// its content. (Seen on GitHub: the lower pull request merged, trunk
    /// turned a flag on by itself, the middle one turns it on and the
    /// upper one off again. Resumed, the stack landed with the flag off.)
    #[test]
    fn the_rest_of_a_stack_is_compared_with_its_tip_once_what_is_below_has_landed() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (base, _) = record_change(root, &backend, &first, "flag off", &[("flag.txt", "off\n")]);
        backend.move_bookmark(root, "main", &base).unwrap();
        let (lower, _) = record_change(root, &backend, &base, "lower", &[("lower.txt", "l\n")]);
        let (middle, middle_commit) =
            record_change(root, &backend, &lower, "middle: flag on", &[("flag.txt", "on\n")]);
        let (_, upper_commit) = record_change(
            root,
            &backend,
            &middle,
            "upper: flag off again",
            &[("flag.txt", "off\n"), ("upper.txt", "u\n")],
        );
        let (squash, _) =
            record_change(root, &backend, &base, "lower (#1)", &[("lower.txt", "l\n")]);
        let (flag_on, _) =
            record_change(root, &backend, &squash, "someone turns the flag on", &[("flag.txt", "on\n")]);
        // Every commit of the rest in turn: the first one stands for itself.
        let rest = || {
            backend
                .lands_as_tip(root, "origin", "main", &middle_commit, &middle_commit, &upper_commit)
                .unwrap()
        };

        // Trunk without the landing: what the rest sits on is not on
        // trunk, and nothing can be said.
        assert_eq!(rest(), TipCheck::Unknown);
        // Landed, and nothing else moved: both ways agree.
        backend.move_bookmark(root, "main", &squash).unwrap();
        assert_eq!(rest(), TipCheck::Same);
        // Landed, and trunk has turned the flag on by itself.
        backend.move_bookmark(root, "main", &flag_on).unwrap();
        assert_eq!(
            rest(),
            TipCheck::Differs { paths: vec!["flag.txt".to_owned()], more: 0 }
        );
    }

    /// Trunk and a branch that merged each other before have two merge
    /// bases, and "where the branch left trunk" has two answers. A merge
    /// that then takes the branch in, keeps its last file and drops an
    /// earlier change has to hold what came in from each of them: with
    /// one answer picked, or none, the check looked at the last commit
    /// only and the bookmark went.
    #[test]
    fn landed_check_asks_about_every_place_a_branch_left_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (a, _) = record_change(root, &backend, &first, "trunk side", &[("a.txt", "a\n")]);
        let (b, _) = record_change(root, &backend, &first, "topic side", &[("b.txt", "b\n")]);
        let merge = |parents: [&str; 2], files: &[(&str, &str)], description: &str| -> String {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let ids: Vec<CommitId> = parents
                .iter()
                .map(|p| resolve_change_commit(&repo, p).unwrap().id().clone())
                .collect();
            let store = repo.store().clone();
            let tree = file_tree(&store, files);
            let mut tx = repo.start_transaction();
            let commit = write_commit_with_tree(&mut tx, ids, description, tree);
            pollster::block_on(tx.commit("a merge commit")).unwrap();
            commit.id().hex()
        };
        // Each side takes the other in: from here on there are two.
        let both = [("a.txt", "a\n"), ("b.txt", "b\n"), ("file.txt", "one\n")];
        let on_trunk = merge([&a, &b], &both, "trunk takes the topic side in");
        let on_topic = merge([&b, &a], &both, "the topic takes trunk in");
        let (flag, _) =
            record_change(root, &backend, &on_topic, "topic: flag on", &[("flag.txt", "on\n")]);
        let (topic, head) =
            record_change(root, &backend, &flag, "topic: a file", &[("new.txt", "n\n")]);
        let (line, _) = record_change(root, &backend, &on_trunk, "other", &[("other.txt", "o\n")]);
        let partial = merge(
            [&line, &topic],
            &[
                ("a.txt", "a\n"),
                ("b.txt", "b\n"),
                ("file.txt", "one\n"),
                ("new.txt", "n\n"),
                ("other.txt", "o\n"),
            ],
            "Merge topic, without its flag",
        );
        let whole = merge(
            [&line, &topic],
            &[
                ("a.txt", "a\n"),
                ("b.txt", "b\n"),
                ("file.txt", "one\n"),
                ("flag.txt", "on\n"),
                ("new.txt", "n\n"),
                ("other.txt", "o\n"),
            ],
            "Merge pull request #1",
        );
        let by_head = |landing: &str| {
            backend.landed_check(root, "origin", "main", landing, &head, &head, &head).unwrap()
        };
        backend.move_bookmark(root, "main", &partial).unwrap();
        assert_eq!(
            by_head(&partial),
            LandedCheck::Missing { paths: vec!["flag.txt".to_owned()], more: 0 }
        );
        backend.move_bookmark(root, "main", &whole).unwrap();
        assert_eq!(by_head(&whole), LandedCheck::Landed);
    }

    /// Two flags make a feature, on top of a file it starts with. The
    /// flags were written on two lines that trunk merged one by one before
    /// it merged the feature, so the branch left trunk in two places, one
    /// holding each flag. One tree has to hold everything the feature
    /// brought, whichever span the caller names:
    ///
    /// - The merge of the feature kept the first flag only, and a later
    ///   commit on trunk turned the first off and the second on. Each
    ///   place is accounted for somewhere, one at the merge and one at
    ///   trunk's tip, and at no time did trunk have both flags on.
    /// - The merge kept both flags and dropped the file. Both places are
    ///   accounted for at the merge; the span the caller names, from below
    ///   the file, is not, and that span is what was asked before there
    ///   was more than one place to ask about.
    #[test]
    fn landed_check_wants_one_tree_to_hold_every_place_a_branch_left_trunk() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (off, _) = record_change(
            root,
            &backend,
            &first,
            "flags off",
            &[("flag1.txt", "off\n"), ("flag2.txt", "off\n")],
        );
        let (seed, seed_commit) =
            record_change(root, &backend, &off, "feature: its first file", &[("seed.txt", "s\n")]);
        let (one, _) =
            record_change(root, &backend, &seed, "feature: flag one", &[("flag1.txt", "on\n")]);
        let (two, _) =
            record_change(root, &backend, &seed, "feature: flag two", &[("flag2.txt", "on\n")]);
        let (other, _) = record_change(root, &backend, &off, "other", &[("other.txt", "o\n")]);
        // A merge of two commits with exactly these files.
        let merge = |parents: [&str; 2], files: &[(&str, &str)], description: &str| -> String {
            let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
            let ids: Vec<CommitId> = parents
                .iter()
                .map(|p| resolve_change_commit(&repo, p).unwrap().id().clone())
                .collect();
            let store = repo.store().clone();
            let mut all = vec![("file.txt", "one\n")];
            all.extend_from_slice(files);
            all.sort();
            let tree = file_tree(&store, &all);
            let mut tx = repo.start_transaction();
            let commit = write_commit_with_tree(&mut tx, ids, description, tree);
            pollster::block_on(tx.commit("a merge commit")).unwrap();
            commit.id().hex()
        };
        let (on, no) = ("on\n", "off\n");
        // The feature's head: both lines, both flags on.
        let head = merge(
            [&one, &two],
            &[("flag1.txt", on), ("flag2.txt", on), ("seed.txt", "s\n")],
            "feature: both flags",
        );
        // Trunk takes each line in by itself, and leaves the second flag off.
        let trunk_files = [("flag1.txt", on), ("flag2.txt", no), ("other.txt", "o\n"), ("seed.txt", "s\n")];
        let with_one = merge([&other, &one], &trunk_files, "trunk takes flag one in");
        let with_two = merge([&with_one, &two], &trunk_files, "trunk takes flag two in, off");
        // Asked with the feature's whole span, and with its head alone.
        let whole_span = |landing: &str| {
            backend
                .landed_check(root, "origin", "main", landing, &head, &seed_commit, &head)
                .unwrap()
        };
        let by_head = |landing: &str| {
            backend.landed_check(root, "origin", "main", landing, &head, &head, &head).unwrap()
        };

        // The merge of the feature keeps the first flag only.
        let partial = merge([&with_two, &head], &trunk_files, "Merge feature, first flag only");
        let (swapped, _) = record_change(
            root,
            &backend,
            &partial,
            "swap the flags",
            &[("flag1.txt", "off\n"), ("flag2.txt", "on\n")],
        );
        let no_second = LandedCheck::Missing { paths: vec!["flag2.txt".to_owned()], more: 0 };
        backend.move_bookmark(root, "main", &partial).unwrap();
        assert_eq!(whole_span(&partial), no_second);
        assert_eq!(by_head(&partial), no_second);
        // With the flags swapped on trunk, each half is somewhere and the
        // whole is nowhere.
        backend.move_bookmark(root, "main", &swapped).unwrap();
        assert_eq!(whole_span(&partial), no_second);
        assert_eq!(by_head(&partial), no_second);

        // The merge keeps both flags and drops the file.
        let without_seed = merge(
            [&with_two, &head],
            &[("flag1.txt", on), ("flag2.txt", on), ("other.txt", "o\n")],
            "Merge feature, without its first file",
        );
        backend.move_bookmark(root, "main", &without_seed).unwrap();
        assert_eq!(
            whole_span(&without_seed),
            LandedCheck::Missing { paths: vec!["seed.txt".to_owned()], more: 0 }
        );
        // And the merge that keeps everything is a landing.
        let everything = merge(
            [&with_two, &head],
            &[("flag1.txt", on), ("flag2.txt", on), ("other.txt", "o\n"), ("seed.txt", "s\n")],
            "Merge pull request #1",
        );
        backend.move_bookmark(root, "main", &everything).unwrap();
        assert_eq!(whole_span(&everything), LandedCheck::Landed);
        assert_eq!(by_head(&everything), LandedCheck::Landed);
    }

    /// The sweep after a landing abandons the landed commits and nothing
    /// may sit on them then: jj would rebase a child onto what was below
    /// them, and its tree would lose what they hold. A change started on
    /// one after the caller looked stops the sweep, with its tree as it
    /// was.
    #[test]
    fn abandon_landed_refuses_while_a_change_sits_on_the_landed_commits() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (landed, landed_commit) =
            record_change(root, &backend, &first, "landed: flag on", &[("flag.txt", "on\n")]);
        let (follow, follow_commit) =
            record_change(root, &backend, &landed, "follow-up", &[("uses_flag.txt", "x\n")]);

        let err = backend
            .abandon_landed(root, std::slice::from_ref(&landed_commit))
            .unwrap_err();
        assert!(err.to_string().contains("on the landed commits"), "{err}");
        let snapshot = backend.open(root).unwrap();
        assert!(snapshot.nodes.iter().any(|n| n.id == landed), "nothing was abandoned");
        assert!(
            resolved_commit_id(root, &follow).starts_with(&follow_commit),
            "the follow-up is untouched"
        );
        assert_eq!(git(root, &["show", &format!("{follow_commit}:flag.txt")]), "on");

        // With nothing on them, they go.
        backend.rebase_change(root, &follow, &first).unwrap();
        backend
            .abandon_landed(root, std::slice::from_ref(&landed_commit))
            .unwrap();
        let snapshot = backend.open(root).unwrap();
        assert!(!snapshot.nodes.iter().any(|n| n.id == landed));
    }

    /// Cleanup after a landing deletes a bookmark only while it points at
    /// the commit that landed. A bookmark that moved, by a rewrite or by
    /// an edit the working copy has not recorded yet, stays.
    #[test]
    fn delete_bookmark_at_spares_a_bookmark_that_moved() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let commit_of = |id: &str| {
            let snapshot = backend.open(root).unwrap();
            snapshot.nodes.iter().find(|n| n.id == id).unwrap().commit_id.clone()
        };
        let (topic, planned) = record_change(root, &backend, &first, "topic", &[("t.txt", "t\n")]);
        backend.create_bookmark(root, "topic", &topic).unwrap();

        // Reworded since: the same change, another commit.
        backend.describe(root, &topic, "topic, reworded").unwrap();
        let err = backend.delete_bookmark_at(root, "topic", &planned).unwrap_err();
        assert!(err.to_string().contains("no longer points at"), "{err}");
        assert!(backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "topic"));

        // Edited in the working copy, with nothing having recorded the
        // edit yet: the mutation records it first, and then refuses.
        backend.edit_change(root, &topic).unwrap();
        let planned = commit_of(&topic);
        std::fs::write(root.join("late.txt"), "late\n").unwrap();
        let err = backend.delete_bookmark_at(root, "topic", &planned).unwrap_err();
        assert!(err.to_string().contains("no longer points at"), "{err}");
        assert!(backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "topic"));

        // Unmoved, it goes.
        let planned = commit_of(&topic);
        backend.delete_bookmark_at(root, "topic", &planned).unwrap();
        assert!(!backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "topic"));
    }

    /// Cleanup abandons landed changes by commit id, so a change edited
    /// since (here in the working copy, not yet recorded) is refused
    /// whole and nothing is lost.
    #[test]
    fn abandoning_by_commit_id_refuses_a_change_edited_since() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let first = build_colocated_repo(root, &backend);
        let (lower, lower_commit) =
            record_change(root, &backend, &first, "lower", &[("l.txt", "l\n")]);
        let (upper, upper_commit) =
            record_change(root, &backend, &lower, "upper", &[("u.txt", "u\n")]);
        backend.edit_change(root, &upper).unwrap();
        std::fs::write(root.join("late.txt"), "late\n").unwrap();

        let err = backend
            .abandon_changes(root, &[upper_commit, lower_commit.clone()])
            .unwrap_err();
        assert!(err.to_string().contains("has been rewritten"), "{err}");
        let snapshot = backend.open(root).unwrap();
        assert!(snapshot.nodes.iter().any(|n| n.id == lower));
        assert!(snapshot.nodes.iter().any(|n| n.id == upper));
        assert!(root.join("late.txt").exists());
        // The untouched one alone still goes.
        backend.abandon_changes(root, &[lower_commit]).unwrap();
        assert!(!backend.open(root).unwrap().nodes.iter().any(|n| n.id == lower));
        assert!(root.join("late.txt").exists());
    }

    fn build_conflicted_repo(root: &Path, backend: &JjBackend) -> (String, String, String) {
        conflicting_notes(root, backend, "base\n", "ours\n", "theirs\n")
    }

    fn conflicting_notes(
        root: &Path,
        backend: &JjBackend,
        base: &str,
        ours: &str,
        theirs_text: &str,
    ) -> (String, String, String) {
        let settings = test_settings();
        let (_workspace, repo) =
            pollster::block_on(Workspace::init_simple(&settings, root, DEFAULT)).unwrap();
        let store = repo.store().clone();
        let root_commit_id = store.root_commit_id().clone();
        let mut tx = repo.start_transaction();
        let base = write_commit_with_tree(
            &mut tx,
            vec![root_commit_id],
            "base: shared notes",
            file_tree(&store, &[("notes.txt", base)]),
        );
        tx.repo_mut()
            .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(base.id().clone()));
        let _ours = write_commit_with_tree(
            &mut tx,
            vec![base.id().clone()],
            "feat: ours",
            file_tree(&store, &[("notes.txt", ours)]),
        );
        let theirs = write_commit_with_tree(
            &mut tx,
            vec![base.id().clone()],
            "feat: theirs",
            file_tree(&store, &[("notes.txt", theirs_text)]),
        );
        write_commit_with_tree(
            &mut tx,
            vec![theirs.id().clone()],
            "docs: readme only",
            file_tree(&store, &[("notes.txt", theirs_text), ("README.md", "hi\n")]),
        );
        pollster::block_on(tx.commit("set up conflicting siblings")).unwrap();

        let before = backend.open(root).unwrap();
        assert!(before.conflicts.is_empty());
        let ours_id = node_by_description(&before, "feat: ours").id.clone();
        let theirs_id = node_by_description(&before, "feat: theirs").id.clone();
        let child_id = node_by_description(&before, "docs: readme only").id.clone();
        backend.rebase_change(root, &theirs_id, &ours_id).unwrap();
        (ours_id, theirs_id, child_id)
    }

    #[test]
    fn resolve_regions_preserves_bytes_rejects_stale_choices_and_undoes_per_file() {
        use RegionChoice::*;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let backend = test_backend();
        let text = |side: &str| format!("{side}\r\n{}end {side}", "common\r\n".repeat(10));
        let (_, id, child) =
            conflicting_notes(root, &backend, &text("base"), &text("a"), &text("b"));
        backend.edit_change(root, &id).unwrap();
        let revision = || {
            let diff = backend.change_diff(root, &id).unwrap();
            let FileDiffContent::Conflict {
                revision: Some(key),
                ..
            } = &diff.files[0].content
            else {
                panic!("missing conflict")
            };
            key.clone()
        };
        let read = || std::fs::read_to_string(root.join("notes.txt")).unwrap();
        let apply = |key: &str, choices: &[_]| {
            backend.resolve_regions(root, &id, "notes.txt", key, choices)
        };
        let before = revision();
        // A partial resolution in a child changes its conflict even when
        // both commits still have a conflict at that path.
        backend
            .resolve_regions(root, &child, "notes.txt", &before, &[Some(Both), None])
            .unwrap();
        let partial = backend.open(root).unwrap();
        assert_eq!(partial.conflicts.len(), 2);
        assert!(partial.conflicts.iter().all(|c| c.inherited.is_empty()));
        backend.undo(root).unwrap();
        let original = read();
        let operations = || backend.open(root).unwrap().operations.len();
        let count = operations();
        assert!(apply(&before, &[None, None]).is_err());
        assert!(apply(&before, &[Some(Both)]).is_err());
        assert!(apply(&before, &[Some(Side(2)), None]).is_err());
        assert_eq!(operations(), count);

        apply(&before, &[Some(Side(0)), None]).unwrap();
        assert_eq!(operations(), count + 1);
        assert!(read().starts_with("a\r\ncommon\r\n"));
        assert_eq!(read().matches("<<<<<<<").count(), 1);
        assert!(apply(&before, &[Some(Both)]).is_err());
        assert_eq!(operations(), count + 1);
        apply(&revision(), &[Some(Side(1))]).unwrap();
        assert_eq!(read(), text("a").replace("end a", "end b"));

        backend.undo(root).unwrap();
        assert_eq!(read().matches("<<<<<<<").count(), 1);
        backend.undo(root).unwrap();
        assert_eq!(read(), original);
        apply(&revision(), &[Some(Base), Some(Both)]).unwrap();
        assert_eq!(read(), text("base").replace("end base", "end a\nend b"));
        backend.undo(root).unwrap();
        assert_eq!(read(), original);
    }

    /// Points the repo's `ui.merge-editor` at a fake tool: a shell script
    /// with `body` (temp files arrive as `$1`=base `$2`=left `$3`=right
    /// `$4`=output). The script lives outside the workspace so running it
    /// never dirties the working copy. `tool_config` appends extra
    /// `[merge-tools.fake]` keys.
    fn install_fake_merge_tool(root: &Path, scratch: &Path, body: &str, tool_config: &str) {
        let script = scratch.join("fake-merge-tool.sh");
        std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        write_repo_config(
            root,
            &format!(
                "ui.merge-editor = \"fake\"\n[merge-tools.fake]\nprogram = \"{}\"\n\
                 merge-args = [\"$base\", \"$left\", \"$right\", \"$output\"]\n{tool_config}",
                script.display()
            ),
        );
    }

    #[test]
    #[cfg(unix)]
    fn resolve_conflict_records_the_tools_output_and_rebases_descendants() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, child_id) = build_conflicted_repo(dir.path(), &backend);
        // The tool sees all three sides read-only and saves a merge; the
        // capture files pin what the temp files actually contained.
        install_fake_merge_tool(
            dir.path(),
            scratch.path(),
            &format!(
                "cp \"$1\" {s}/got_base; cp \"$2\" {s}/got_left; cp \"$3\" {s}/got_right\n\
                 printf 'merged\\n' > \"$4\"",
                s = scratch.path().display()
            ),
            "",
        );
        let before = backend.open(dir.path()).unwrap();
        assert_eq!(before.resolve_tool.as_deref(), Some("fake"));
        assert_eq!(before.conflicts.len(), 2, "theirs and its child are conflicted");
        let theirs_commit = node_by_description(&before, "feat: theirs").commit_id.clone();

        let outcome = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(outcome.summary, format!("Resolved notes.txt in {theirs_id}"));
        assert_eq!(outcome.target_change.as_deref(), Some(theirs_id.as_str()));

        // The tool got the real sides: the shared base and the two rewrites.
        let read = |name: &str| std::fs::read_to_string(scratch.path().join(name)).unwrap();
        assert_eq!(read("got_base"), "base\n");
        let sides = [read("got_left"), read("got_right")];
        assert!(sides.contains(&"ours\n".to_owned()), "sides: {sides:?}");
        assert!(sides.contains(&"theirs\n".to_owned()), "sides: {sides:?}");

        // The conflict is gone — and the child, which carried the inherited
        // conflict in a file it never touched, auto-resolved through the
        // descendant rebase (its side never diverged from the parent's).
        let after = backend.open(dir.path()).unwrap();
        assert!(after.conflicts.is_empty(), "got {:?}", after.conflicts);
        for id in [&theirs_id, &child_id] {
            assert!(!after.nodes.iter().find(|n| &n.id == id).unwrap().has_conflict);
        }
        assert_eq!(
            after.operations[0].description,
            format!("Resolve conflicts in commit {}", full_commit_hex(&after, &theirs_commit)),
        );
        // The rewritten change now diffs as plain resolved content.
        let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
        let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
        assert!(!file.has_conflict);
        let FileDiffContent::Text { hunks, .. } = &file.content else {
            panic!("expected text content");
        };
        let added: Vec<String> = hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind == DiffLineKind::Added)
            .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(added, vec!["merged"]);
    }

    /// The full commit hex for an operation-description assertion: the
    /// snapshot only carries the short id, so match by prefix against the
    /// recorded description.
    fn full_commit_hex(snapshot: &RepoSnapshot, short_commit_id: &str) -> String {
        let op = &snapshot.operations[0];
        let hex = op
            .description
            .rsplit(' ')
            .next()
            .unwrap_or_default()
            .to_owned();
        assert!(
            hex.starts_with(short_commit_id),
            "operation \u{201c}{}\u{201d} does not name commit {short_commit_id}",
            op.description
        );
        hex
    }

    #[test]
    #[cfg(unix)]
    fn resolve_conflict_on_the_working_copy_updates_the_disk() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
        install_fake_merge_tool(dir.path(), scratch.path(), "printf 'merged\\n' > \"$4\"", "");

        // Make the conflicted change the working copy: the conflict
        // materializes into the file on disk as marker lines.
        backend.edit_change(dir.path(), &theirs_id).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
        assert!(on_disk.contains("<<<<<<<"), "markers materialized, got: {on_disk}");

        let outcome = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap();
        assert!(outcome.operation_id.is_some());

        // The rewritten working copy checked out: the disk has the merge.
        let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
        assert_eq!(on_disk, "merged\n");
        let after = backend.open(dir.path()).unwrap();
        assert!(after.conflicts.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn resolve_conflict_parses_markers_left_by_editing_tools() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
        // A tool that edits conflict markers in place: `$output` arrives
        // pre-populated with the materialized conflict; the tool appends a
        // line and leaves the markers, i.e. resolves nothing but changes
        // the file — a partial resolution.
        install_fake_merge_tool(
            dir.path(),
            scratch.path(),
            &format!(
                "cp \"$4\" {s}/got_output; printf 'trailer\\n' >> \"$4\"",
                s = scratch.path().display()
            ),
            "merge-tool-edits-conflict-markers = true\n",
        );

        let outcome = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(
            outcome.summary,
            format!("Partially resolved notes.txt in {theirs_id} — conflicts remain")
        );

        // The output really was pre-populated with markers, and the change
        // still renders as conflicted afterwards.
        let got = std::fs::read_to_string(scratch.path().join("got_output")).unwrap();
        assert!(got.contains("<<<<<<<"), "pre-populated output, got: {got}");
        let after = backend.open(dir.path()).unwrap();
        assert!(after
            .conflicts
            .iter()
            .any(|c| c.node_id.as_deref() == Some(theirs_id.as_str())
                && c.paths == vec!["notes.txt"]));
    }

    #[test]
    #[cfg(unix)]
    fn resolve_conflict_refusals_record_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
        let ops_before = backend.open(dir.path()).unwrap().operations.len();

        // The tool was closed without completing (nonzero exit).
        install_fake_merge_tool(dir.path(), scratch.path(), "exit 1", "");
        let err = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap_err();
        assert!(err.to_string().contains("closed without completing"), "got {err}");

        // The tool exited fine but never wrote the output file.
        install_fake_merge_tool(dir.path(), scratch.path(), "exit 0", "");
        let err = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap_err();
        assert!(err.to_string().contains("without saving"), "got {err}");

        // Not a conflict / not a file / immutable target — refused before
        // any tool launches.
        install_fake_merge_tool(dir.path(), scratch.path(), "printf 'x\\n' > \"$4\"", "");
        let err = backend
            .resolve_conflict(dir.path(), &ours_id, "notes.txt")
            .unwrap_err();
        assert!(err.to_string().contains("has no conflict"), "got {err}");
        let err = backend
            .resolve_conflict(dir.path(), &theirs_id, "missing.txt")
            .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "got {err}");
        let snapshot = backend.open(dir.path()).unwrap();
        let base_id = node_by_description(&snapshot, "base: shared notes").id.clone();
        let err = backend
            .resolve_conflict(dir.path(), &base_id, "notes.txt")
            .unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");

        // Config that cannot run: a bare unknown tool name, and the CLI's
        // builtin TUI editor Jiji cannot host. Both refuse without spawning.
        write_repo_config(dir.path(), "ui.merge-editor = \"sometool\"\n");
        let err = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap_err();
        assert!(err.to_string().contains("merge-args"), "got {err}");
        write_repo_config(dir.path(), "ui.merge-editor = \":builtin\"\n");
        let err = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap_err();
        assert!(err.to_string().contains("Jiji cannot run"), "got {err}");
        // A broken tool config also hides the snapshot's Resolve affordance
        // instead of failing the snapshot.
        let snapshot = backend.open(dir.path()).unwrap();
        assert_eq!(snapshot.resolve_tool, None);

        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations.len(), ops_before, "no operation recorded");
    }

    #[test]
    #[cfg(unix)]
    fn resolve_conflict_refuses_when_the_file_changed_under_the_tool() {
        let dir = tempfile::tempdir().unwrap();
        let scratch = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
        backend.edit_change(dir.path(), &theirs_id).unwrap();

        // While the merge window is "open", the user also edits the
        // conflicted file on disk. The post-tool sync snapshots that edit,
        // so the conflict the tool resolved is no longer what the change
        // holds — recording the tool's output would silently discard the
        // manual edit. The CLI would clobber it; Jiji refuses.
        install_fake_merge_tool(
            dir.path(),
            scratch.path(),
            &format!(
                "printf 'merged\\n' > \"$4\"\nprintf 'sneaky edit\\n' >> \"{}\"",
                dir.path().join("notes.txt").display()
            ),
            "",
        );
        let err = backend
            .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
            .unwrap_err();
        assert!(
            err.to_string().contains("changed while the merge tool was open"),
            "got {err}"
        );

        // The manual edit survived — on disk and snapshotted into `@`.
        let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
        assert!(on_disk.contains("sneaky edit"));
        let after = backend.open(dir.path()).unwrap();
        assert!(after.operations[0].is_snapshot, "the sneaky edit was snapshotted");
        assert!(
            after.conflicts.iter().any(|c| c.node_id.as_deref() == Some(theirs_id.as_str())),
            "the conflict is still recorded"
        );
    }

    #[test]
    fn resolve_conflict_take_theirs_keeps_the_rebased_side() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, child_id) = build_conflicted_repo(dir.path(), &backend);
        let before = backend.open(dir.path()).unwrap();
        assert_eq!(before.conflicts.len(), 2, "theirs and its child are conflicted");
        let theirs_commit = node_by_description(&before, "feat: theirs").commit_id.clone();

        // No merge tool needed: taking a side works with nothing configured.
        let outcome = backend
            .resolve_conflict_take(dir.path(), &theirs_id, "notes.txt", ConflictSide::Theirs)
            .unwrap();
        assert!(outcome.operation_id.is_some());
        assert_eq!(
            outcome.summary,
            format!("Resolved notes.txt in {theirs_id} by taking theirs")
        );
        assert_eq!(outcome.target_change.as_deref(), Some(theirs_id.as_str()));

        // Side #2 is the rebased revision's content; the conflict is gone
        // and the child auto-resolved through the descendant rebase.
        let after = backend.open(dir.path()).unwrap();
        assert!(after.conflicts.is_empty(), "got {:?}", after.conflicts);
        for id in [&theirs_id, &child_id] {
            assert!(!after.nodes.iter().find(|n| &n.id == id).unwrap().has_conflict);
        }
        assert_eq!(
            after.operations[0].description,
            format!("Resolve conflicts in commit {}", full_commit_hex(&after, &theirs_commit)),
        );
        let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
        let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
        assert!(!file.has_conflict);
        let FileDiffContent::Text { hunks, .. } = &file.content else {
            panic!("expected text content");
        };
        let added: Vec<String> = hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind == DiffLineKind::Added)
            .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
            .collect();
        assert_eq!(added, vec!["theirs"]);
    }

    #[test]
    fn resolve_conflict_take_ours_updates_the_disk_and_undoes() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);

        // Make the conflicted change the working copy so the take's effect
        // is visible on disk.
        backend.edit_change(dir.path(), &theirs_id).unwrap();
        let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
        assert!(on_disk.contains("<<<<<<<"), "markers materialized, got: {on_disk}");

        // Side #1 is the rebase destination's content — the change's own
        // version is discarded, so the file drops out of its diff entirely.
        let outcome = backend
            .resolve_conflict_take(dir.path(), &theirs_id, "notes.txt", ConflictSide::Ours)
            .unwrap();
        assert_eq!(
            outcome.summary,
            format!("Resolved notes.txt in {theirs_id} by taking ours")
        );
        let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
        assert_eq!(on_disk, "ours\n");
        let after = backend.open(dir.path()).unwrap();
        assert!(after.conflicts.is_empty());
        let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
        assert!(
            diff.files.iter().all(|f| f.path != "notes.txt"),
            "taking the parent side leaves no diff for the file"
        );

        // The op log undoes the take: the conflict (and its markers on
        // disk) come back.
        let op_id = outcome.operation_id.unwrap();
        backend.revert_operation(dir.path(), &op_id).unwrap();
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.conflicts.len(), 2, "got {:?}", after.conflicts);
        assert!(after.nodes.iter().find(|n| n.id == theirs_id).unwrap().has_conflict);
        let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
        assert!(on_disk.contains("<<<<<<<"), "markers rematerialized, got: {on_disk}");
    }

    #[test]
    fn resolve_conflict_take_refuses_many_sided_conflicts() {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();

        let (a_id, c_id) = three_sided_notes(dir.path(), &backend);
        let before = backend.open(dir.path()).unwrap();
        assert!(
            before.conflicts.iter().any(|c| c.node_id.as_deref() == Some(c_id.as_str())),
            "C is conflicted, got {:?}",
            before.conflicts
        );
        let ops_before = before.operations.len();

        let err = backend
            .resolve_conflict_take(dir.path(), &c_id, "notes.txt", ConflictSide::Ours)
            .unwrap_err();
        assert!(err.to_string().contains("has 3 sides"), "got {err}");

        // The refusals shared with the external-tool path answer the same
        // way without a tool configured: clean changes and immutable ones.
        let err = backend
            .resolve_conflict_take(dir.path(), &a_id, "notes.txt", ConflictSide::Ours)
            .unwrap_err();
        assert!(err.to_string().contains("has no conflict"), "got {err}");
        let base_id = node_by_description(&before, "base: shared notes").id.clone();
        let err = backend
            .resolve_conflict_take(dir.path(), &base_id, "notes.txt", ConflictSide::Theirs)
            .unwrap_err();
        assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");

        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations.len(), ops_before, "no operation recorded");
    }
}
