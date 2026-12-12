//! Shared validation and affected changes for a rebase, independent of graph filters.

use super::*;

pub(super) fn inputs(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
    destination_ids: &[String],
    with_descendants: bool,
) -> Result<(Commit, Vec<Commit>), BackendError> {
    let commit = resolve_change_commit_for_mutation(repo, change_id)?;
    check_mutable(workspace, repo.as_ref(), &commit, change_id)?;
    // No immutability gate on a destination: it is only pointed at,
    // never rewritten — rebasing onto trunk is the canonical case.
    let destinations: Vec<Commit> = destination_ids
        .iter()
        .map(|id| resolve_change_commit_for_mutation(repo, id))
        .collect::<Result<_, _>>()?;
    // Several destinations are the parents of a merge. One may be the
    // root commit, as it always could.
    if destinations.len() != 1 {
        check_merge_parents(repo.as_ref(), destination_ids, &destinations)?;
    }
    if destinations
        .iter()
        .any(|destination| destination.id() == commit.id())
    {
        return Err(BackendError::MutationFailed(format!(
            "cannot rebase {change_id} onto itself"
        )));
    }
    // A descendant destination is a cycle when descendants come along;
    // moving a lone change onto its descendant is fine (that is how two
    // adjacent changes swap order).
    if let Some(at) = destinations
        .iter()
        .position(|destination| is_ancestor(repo.as_ref(), commit.id(), destination.id()))
        .filter(|_| with_descendants)
    {
        return Err(BackendError::MutationFailed(format!(
            "cannot rebase {change_id} onto its own descendant {}",
            destination_ids[at]
        )));
    }
    Ok((commit, destinations))
}

pub(super) fn preview(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    source: Commit,
) -> Result<RebasePreview, BackendError> {
    let ids: Vec<_> = all_revisions(
        RevsetExpression::commits(vec![source.id().clone()]).descendants(),
        repo.as_ref(),
    )?;
    let wc = repo.view().get_wc_commit_id(workspace.workspace_name());
    Ok(RebasePreview {
        descendants: ids.len().saturating_sub(1),
        includes_working_copy: wc.is_some_and(|id| ids.contains(id)),
    })
}
