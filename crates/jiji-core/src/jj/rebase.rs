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
    pub parents: Vec<CommitId>,
    pub children: Vec<CommitId>,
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
    if request.mode.inserts() && destination_ids.len() != 1 {
        return Err(BackendError::MutationFailed(
            "Pick one change to insert next to.".into(),
        ));
    }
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
        .filter(|_| request.mode == RebaseMode::Stack)
    {
        return Err(BackendError::MutationFailed(format!(
            "cannot rebase {change_id} onto its own descendant {}",
            destination_ids[at]
        )));
    }
    let anchor = &destinations[0];
    let mut parents: Vec<_> = destinations.iter().map(|c| c.id().clone()).collect();
    let children = match request.mode {
        RebaseMode::Before => {
            parents = unselected(anchor.parent_ids(), &selected, root.parent_ids());
            vec![anchor.id().clone()]
        }
        RebaseMode::After => {
            // A direct child in the selection is removed first. Its outside
            // children, and all siblings (even filtered ones), go above it.
            let mut below = parents.clone();
            if root.parent_ids().contains(anchor.id()) {
                below.extend(selected.clone());
            }
            all_revisions(
                RevsetExpression::commits(below)
                    .children()
                    .minus(&RevsetExpression::commits(selected.clone())),
                repo.as_ref(),
            )?
        }
        _ => Vec::new(),
    };
    if !children.is_empty() {
        let immutable = immutable_heads_expression(workspace, repo.as_ref())?
            .union(&RevsetExpression::root())
            .ancestors();
        let blocked: Vec<_> = all_revisions(
            RevsetExpression::commits(children.clone()).intersection(&immutable),
            repo.as_ref(),
        )?;
        if let Some(id) = blocked.first() {
            return Err(BackendError::ImmutableChange(display_id_of(
                repo.as_ref(),
                id,
            )?));
        }
    }
    Ok(Inputs {
        root,
        selected,
        parents,
        children,
    })
}

/// Cut a contiguous selection out of the graph, preserving parent order.
fn unselected(parents: &[CommitId], selected: &[CommitId], base: &[CommitId]) -> Vec<CommitId> {
    let mut out = Vec::new();
    for parent in parents {
        for id in if selected.contains(parent) {
            base
        } else {
            std::slice::from_ref(parent)
        } {
            if !out.contains(id) {
                out.push(id.clone());
            }
        }
    }
    out
}

pub(super) fn preview(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    inputs: Inputs,
) -> Result<RebasePreview, BackendError> {
    let mut starts = inputs.children;
    starts.push(inputs.root.id().clone());
    let ids: Vec<_> = all_revisions(
        RevsetExpression::commits(starts).descendants(),
        repo.as_ref(),
    )?;
    let wc = repo.view().get_wc_commit_id(workspace.workspace_name());
    Ok(RebasePreview {
        descendants: ids.len().saturating_sub(inputs.selected.len()),
        includes_working_copy: wc.is_some_and(|id| ids.contains(id)),
    })
}

impl RebaseRequest {
    pub(crate) fn summary(&self, descendants: usize, moved: bool) -> String {
        let id = self.sources.last().expect("checked selection");
        let count = self.sources.len();
        let dest = name_list(&self.destinations);
        let suffix = if descendants == 1 { "" } else { "s" };
        match self.mode {
            RebaseMode::Stack if descendants == 0 => format!("Rebased {id} onto {dest}"),
            RebaseMode::Stack => {
                format!("Rebased {id} and {descendants} descendant{suffix} onto {dest}")
            }
            RebaseMode::Only if !moved => {
                format!("Moved {descendants} descendant{suffix} of {id} onto {dest}")
            }
            mode if count > 1 => format!("Moved {count} changes {} {dest}", mode.preposition()),
            mode => format!("Moved {id} {} {dest}", mode.preposition()),
        }
    }
}
