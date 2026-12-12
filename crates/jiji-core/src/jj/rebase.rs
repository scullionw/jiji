//! Shared validation and affected changes for a rebase, independent of graph filters.

use super::*;

pub(super) fn chain(repo: &Arc<ReadonlyRepo>, ids: &[String]) -> Result<Vec<Commit>, BackendError> {
    let commits: Vec<_> = ids
        .iter()
        .map(|id| resolve_change_commit_for_mutation(repo, id))
        .collect::<Result<_, _>>()?;
    if commits.is_empty()
        || commits
            .windows(2)
            .any(|pair| pair[0].parent_ids() != std::slice::from_ref(pair[1].id()))
    {
        return Err(BackendError::MutationFailed(
            "Select one contiguous stack.".into(),
        ));
    }
    Ok(commits)
}

pub(super) struct Inputs {
    pub root: Commit,
    pub selected: Vec<CommitId>,
    pub destinations: Vec<Commit>,
}

pub(super) fn inputs(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    request: &RebaseRequest,
) -> Result<Inputs, BackendError> {
    let mut commits = chain(repo, &request.sources)?;
    let selected: Vec<_> = commits.iter().map(|c| c.id().clone()).collect();
    let root = commits.pop().expect("a checked chain is non-empty");
    let change_id = &request.sources[selected.len() - 1];
    check_mutable(workspace, repo.as_ref(), &root, change_id)?;
    let destination_ids = &request.destinations;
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
        .any(|destination| selected.contains(destination.id()))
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
        .position(|destination| is_ancestor(repo.as_ref(), root.id(), destination.id()))
        .filter(|_| request.with_descendants)
    {
        return Err(BackendError::MutationFailed(format!(
            "cannot rebase {change_id} onto its own descendant {}",
            destination_ids[at]
        )));
    }
    Ok(Inputs {
        root,
        selected,
        destinations,
    })
}

pub(super) fn preview(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    inputs: Inputs,
) -> Result<RebasePreview, BackendError> {
    let ids: Vec<_> = all_revisions(
        RevsetExpression::commits(vec![inputs.root.id().clone()]).descendants(),
        repo.as_ref(),
    )?;
    let wc = repo.view().get_wc_commit_id(workspace.workspace_name());
    Ok(RebasePreview {
        descendants: ids.len().saturating_sub(inputs.selected.len()),
        includes_working_copy: wc.is_some_and(|id| ids.contains(id)),
    })
}
