//! Synchronizing the checkout with another jj process. RepoWriteLock
//! serializes Jiji's own writers, but the CLI cannot see that lock.
use super::*;
use jj_lib::transaction::UnpublishedOperation;

/// Don't turn the observation of another writer's work into an independent
/// branch of the operation log. The next watcher event carries its new head.
pub(super) fn require_current(repo: &ReadonlyRepo) -> Result<(), BackendError> {
    let heads = repo
        .op_heads_store()
        .get_op_heads()
        .block_on()
        .map_err(mutation_err)?;
    if heads.as_slice() != std::slice::from_ref(repo.op_id()) {
        return Err(BackendError::StalePreview);
    }
    Ok(())
}

/// The CLI can advance the operation while we read the working tree, import
/// a Git commit or write the index. Prepare the operation first. Use the
/// same store lock and update as UnpublishedOperation::publish, checking
/// the parent *inside* the lock. A lost race leaves only unreferenced
/// objects for jj's GC. Never finish the working copy against those objects.
pub(super) fn publish(
    repo: &ReadonlyRepo,
    tx: Transaction,
    description: &str,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    let next = tx.write(description).block_on().map_err(mutation_err)?;
    publish_current(repo, || Ok(next))
}

/// A checkout must verify the operation *before* exporting Git HEAD or
/// updating the index. Run those writes under the same operation lock as
/// publication. A snapshot with no such side effects can prepare first.
pub(super) fn publish_current(
    repo: &ReadonlyRepo,
    prepare: impl FnOnce() -> Result<UnpublishedOperation, BackendError>,
) -> Result<Arc<ReadonlyRepo>, BackendError> {
    let heads = repo.op_heads_store();
    let _lock = heads.lock().block_on().map_err(mutation_err)?;
    require_current(repo)?;
    let next = prepare()?.leave_unpublished();
    heads
        .update_op_heads(next.operation().parent_ids(), next.op_id())
        .block_on()
        .map_err(mutation_err)?;
    Ok(next)
}

/// jj writes detached Git HEAD before publishing the corresponding operation.
/// Only consult its reflog on a *changed* HEAD. A recent matching export
/// should be left for the writer to finish. Bound the hint in case a CLI
/// crashed between the two writes. Missing or disabled reflogs still get
/// the operation checks above.
pub(super) fn pending_export(
    workspace: &Workspace,
    repo: &ReadonlyRepo,
    target: Option<&CommitId>,
) -> bool {
    let Ok(backend) = git::get_git_backend(repo.store()) else {
        return false;
    };
    let Ok(git_repo) = backend.open_git_repo_at_workdir(workspace.workspace_root()) else {
        return false;
    };
    // Use the file time, independent of the user's configured commit time.
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(30);
    let recent = git_repo
        .git_dir()
        .join("HEAD")
        .metadata()
        .and_then(|m| m.modified())
        .is_ok_and(|time| time.elapsed().is_ok_and(|age| age <= WINDOW));
    if !recent {
        return false;
    }
    let Ok(head) = git_repo.head() else {
        return false;
    };
    let Some(target) = target else {
        // A move onto the root has no commit to log. jj writes its
        // reserved unborn ref instead of a detached object ID.
        return head.is_unborn()
            && head
                .referent_name()
                .is_some_and(|name| name.as_bstr() == "refs/jj/root");
    };
    if !head.is_detached() {
        return false;
    }
    let mut log = head.log_iter();
    let Ok(Some(mut entries)) = log.rev() else {
        return false;
    };
    let Some(Ok(entry)) = entries.next() else {
        return false;
    };
    entry.message == "export from jj" && entry.new_oid.as_bytes() == target.as_bytes()
}
