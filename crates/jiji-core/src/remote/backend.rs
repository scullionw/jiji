//! One typed allowlist generates both the client and the handler. New
//! RepoBackend methods are never exposed to the transport by default.
use std::path::Path;
use std::sync::Arc;

use serde::de::DeserializeOwned;

use crate::backend::ArchiveAction;
use crate::jj::hidden::HiddenEntry;
use crate::snapshot::*;
use crate::{completion, convergence, inspect, tags, JjBackend, RepoBackend};

use super::server::parse;
use super::wire::{reply, Request};
use super::{diff, failed, Hub, Result};

// Deserialize owned arguments once and lend them to the backend.
trait Param<'a> {
    type Owned: DeserializeOwned + 'a;
    fn view(value: &'a Self::Owned) -> Self;
}

impl<'a, T: ToOwned + ?Sized + 'a> Param<'a> for &'a T
where
    T::Owned: DeserializeOwned,
{
    type Owned = T::Owned;
    fn view(value: &'a Self::Owned) -> Self {
        std::borrow::Borrow::borrow(value)
    }
}

impl<'a, T: ToOwned + ?Sized + 'a> Param<'a> for Option<&'a T>
where
    T::Owned: DeserializeOwned,
{
    type Owned = Option<T::Owned>;
    fn view(value: &'a Self::Owned) -> Self {
        value.as_ref().map(std::borrow::Borrow::borrow)
    }
}

macro_rules! copy_param {
    ($($ty:ty),*) => {$(
        impl<'a> Param<'a> for $ty {
            type Owned = Self;
            fn view(value: &Self) -> Self { *value }
        }
    )*};
}
copy_param!(bool, usize, ConflictSide);

fn unsupported() -> crate::BackendError {
    failed("This action needs a local workspace. Run it directly on the host.")
}

macro_rules! methods {
    (
        $($mode:ident $name:ident($($arg:ident: $ty:ty),*) -> $out:ty;)*
        @local { $($disabled:ident($($unused:ident: $ut:ty),*) -> $res:ty;)* }
    ) => {
        pub(super) fn dispatch(backend: &JjBackend, path: &Path, request: Request) -> Result<Vec<u8>> {
            match request.method.as_str() {
                $(stringify!($name) => {
                    let ($($arg,)*): ($(<$ty as Param>::Owned,)*) = parse(request.args)?;
                    let pinned;
                    let repo = if stringify!($mode) == "write" {
                        pinned = backend.for_remote_write(request.expected.ok_or_else(|| failed("Missing operation."))?);
                        &pinned
                    } else {
                        backend
                    };
                    reply(repo.$name(path, $(<$ty as Param>::view(&$arg)),*)?)
                })*
                _ => Err(failed("Unknown workspace operation.")),
            }
        }

        impl RepoBackend for Hub {
            $(
                fn $name(&self, root: &Path, $($arg: $ty),*) -> Result<$out> {
                    let connection = self.connection(root)?;
                    let guard = if stringify!($mode) == "write" { Some(self.expected(&connection)?) } else { None };
                    connection.wire.call(stringify!($name), ($($arg,)*), guard)
                }
            )*
            $(
                fn $disabled(&self, _: &Path, $($unused: $ut),*) -> Result<$res> {
                    Err(unsupported())
                }
            )*

            fn open(&self, path: &Path) -> Result<RepoSnapshot> {
                self.graph_snapshot(path, None, 0, false)
            }
            fn open_with(&self, path: &Path, view: &SnapshotView) -> Result<RepoSnapshot> {
                self.graph_snapshot(path, Some(view), 0, false)
            }
            fn refresh(&self, path: &Path) -> Result<RepoSnapshot> {
                self.graph_snapshot(path, None, 0, true)
            }
            fn refresh_with(&self, path: &Path, view: &SnapshotView) -> Result<RepoSnapshot> {
                self.graph_snapshot(path, Some(view), 0, true)
            }
            fn graph_snapshot(&self, path: &Path, view: Option<&SnapshotView>, extra: usize, sync: bool) -> Result<RepoSnapshot> {
                let c = self.connection(path)?;
                let mut cache = c.graph.lock().unwrap();
                let known = cache.as_ref().map(|(id, _)| *id);
                let (id, graph): (u64, Option<RepoSnapshot>) = c.wire.call("graph", (view, extra, sync, known), None)?;
                if let Some(mut graph) = graph {
                    graph.repo_path = c.endpoint.key();
                    graph.backend = "ssh".into();
                    graph.resolve_tool = None;
                    graph.git_remotes.clear();
                    graph.gerrit = None;
                    for workspace in &mut graph.workspaces {
                        workspace.path = None;
                    }
                    *cache = Some((id, Arc::new(graph)));
                }
                cache.as_ref().filter(|(n, _)| *n == id)
                    .map(|(_, graph)| graph.as_ref().clone())
                    .ok_or_else(|| failed("Missing remote snapshot. Reconnect and refresh."))
            }
            fn paged_diff(&self, path: &Path, op: &str, from: Option<&str>, to: &str, whitespace: bool)
                -> Result<Option<Arc<dyn crate::reader::Reader>>> {
                diff::open(self, path, op, from, to, whitespace).map(Some)
            }
            fn new_merge_change(&self, path: &Path, request: &NewMergeRequest<'_>) -> Result<MutationOutcome> {
                let c = self.connection(path)?;
                c.wire.call("merge", (request.parents, request.description, request.move_bookmarks), Some(self.expected(&c)?))
            }
            fn edit_metadata(&self, path: &Path, change: &str, edit: MetadataEdit<'_>) -> Result<MutationOutcome> {
                let c = self.connection(path)?;
                c.wire.call("metadata", (change, edit), Some(self.expected(&c)?))
            }
            fn update_tag(&self, path: &Path, name: &str, action: &tags::Action, expected: &str) -> Result<MutationOutcome> {
                if matches!(action, tags::Action::Publish(_) | tags::Action::DeletePublished(_)) {
                    return Err(unsupported());
                }
                let c = self.connection(path)?;
                c.wire.call("tag", (name, action, expected), Some(self.expected(&c)?))
            }
        }
    };
}

methods! {
    read hidden() -> Vec<HiddenEntry>;
    read revset_index() -> completion::RevsetIndex;
    read change_detail(change_id: &str) -> ChangeDetail;
    read change_diff(change_id: &str) -> ChangeDiff;
    read compare_diff(from_change_id: &str, to_change_id: &str) -> ChangeDiff;
    read interdiff(from: &str, to: &str) -> ChangeDiff;
    read review_identity(revision: &str) -> (String, String);
    read diff_at_operation(operation_id: &str, from: Option<&str>, to: &str, ignore_whitespace: bool) -> ChangeDiff;
    read preview_convergence(version: &str, choices: &convergence::Choices) -> convergence::Preview;
    read preview_rebase(operation_id: &str, request: &RebaseRequest) -> Option<RebasePreview>;
    read tags() -> tags::Index;
    read change_evolog(change_id: &str) -> ChangeEvolog;
    read file_version(revision: &str, path: &str) -> inspect::Version;
    read file_history(revision: &str, path: &str, limit: usize) -> inspect::History;
    read file_annotate(change_id: &str, file_path: &str) -> FileAnnotation;
    read search_history(query: &str) -> HistorySearch;
    read preview_absorb(change_id: &str, operation: &str) -> AbsorbPreview;

    write archive_at_operation(action: &ArchiveAction, operation: &str, dry_run: bool) -> HiddenEntry;
    write new_change(parent_change_id: &str) -> MutationOutcome;
    write edit_at_operation(change_id: &str, operation_id: Option<&str>) -> MutationOutcome;
    write abandon_at_operation(change_ids: &[String], operation_id: Option<&str>) -> MutationOutcome;
    write squash_changes(sources: &[String], operation_id: Option<&str>) -> MutationOutcome;
    write split_change(change_id: &str, selection: &[SplitSelection], description: &str) -> MutationOutcome;
    write split_siblings(change_id: &str, selection: &[SplitSelection], description: &str, expected: Option<&str>) -> MutationOutcome;
    write converge(version: &str, choices: &convergence::Choices, expected: &str) -> MutationOutcome;
    write parallelize(changes: &[String], expected: Option<&str>) -> MutationOutcome;
    write squash_into(change_id: &str, selection: &[SplitSelection], destination_id: &str) -> MutationOutcome;
    write rebase_at_operation(request: &RebaseRequest, operation_id: Option<&str>) -> MutationOutcome;
    write create_bookmark(name: &str, change_id: &str) -> MutationOutcome;
    write move_bookmark_at_operation(name: &str, change_id: &str, operation_id: Option<&str>) -> MutationOutcome;
    write rename_bookmark(old_name: &str, new_name: &str) -> MutationOutcome;
    write delete_bookmark(name: &str) -> MutationOutcome;
    write delete_bookmark_at(name: &str, commit: &str) -> MutationOutcome;
    write track_bookmark(name: &str, remote: &str) -> MutationOutcome;
    write untrack_bookmark(name: &str, remote: &str) -> MutationOutcome;
    write restore_change_version(change_id: &str, commit_id: &str) -> MutationOutcome;
    write edit_file(key: &inspect::FileKey, text: &str) -> MutationOutcome;
    write revert_operation(op_id: &str) -> MutationOutcome;
    write restore_operation(op_id: &str) -> MutationOutcome;
    write undo() -> MutationOutcome;
    write redo() -> MutationOutcome;
    write resolve_regions(change_id: &str, file_path: &str, revision: &str, choices: &[Option<RegionChoice>]) -> MutationOutcome;
    write resolve_conflict_take(change_id: &str, file_path: &str, side: ConflictSide) -> MutationOutcome;
    write restore_file(change_id: &str, file_path: &str, hunks: Option<&[SplitHunk]>) -> MutationOutcome;
    write duplicate_change(change_id: &str) -> MutationOutcome;
    write revert_change(change_id: &str) -> MutationOutcome;
    write absorb_at_operation(change_id: &str, preview: Option<&AbsorbPreview>) -> MutationOutcome;
    write update_stale_workspace() -> MutationOutcome;
    write forget_workspace(name: &str) -> MutationOutcome;

    @local {
        abandon_landed(_commits: &[String]) -> MutationOutcome;
        rebase_onto_trunk(_remote: &str, _trunk: &str, _change_id: &str, _landed: &[String]) -> MutationOutcome;
        take_over_branch(_request: &TakeOverRequest<'_>) -> MutationOutcome;
        give_back_branch(_name: &str, _remote: &str, _number: u64) -> MutationOutcome;
        delete_remote_bookmark(_name: &str, _remote: &str) -> MutationOutcome;
        push_checked(_names: &[String], _remote: Option<&str>, _confirm: Option<(&GitRemote, Option<&str>)>) -> MutationOutcome;
        git_fetch(_remotes: Option<&[String]>) -> MutationOutcome;
        git_fetch_branch(_remote: &str, _branch: &str) -> MutationOutcome;
        fetch_pr_head(_remote: &str, _number: u64, _bookmark: &str) -> MutationOutcome;
        trunk_text_file(_candidates: &[String]) -> Option<(String, String)>;
        landed_check(_remote: &str, _trunk: &str, _landing: &str, _head: &str, _bottom: &str, _top: &str) -> LandedCheck;
        lands_as_tip(_remote: &str, _trunk: &str, _bottom: &str, _first_top: &str, _tip: &str) -> TipCheck;
        branches_resting_on(_commits: &[String]) -> Vec<String>;
        resolve_conflict(_change_id: &str, _file_path: &str) -> MutationOutcome;
        add_workspace(_name: &str, _destination: &Path, _revision: Option<&str>) -> MutationOutcome;
    }
}
