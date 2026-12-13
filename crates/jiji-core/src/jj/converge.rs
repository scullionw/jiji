//! Keep previews and writes on the same jj-lib convergence algorithm.
//! The UI only supplies choices, never a tree or a list of predecessors.

use super::*;
use crate::convergence::{Choices, Preview, Version};
use jj_lib::backend::Signature;
use jj_lib::converge::{
    self, ConvergeResult, ConvergedAttribute, TreeIdsAndLabels, TruncatedEvolutionGraph,
};

fn solved<T>(field: ConvergedAttribute<T>) -> Option<T> {
    match field {
        ConvergedAttribute::Solved(value) => Some(value),
        ConvergedAttribute::Unsolved { .. } => None,
    }
}

struct Solution {
    graph: TruncatedEvolutionGraph,
    viable: HashSet<CommitId>,
    result: ConvergeResult,
}

fn solution(
    workspace: &Workspace,
    repo: Arc<ReadonlyRepo>,
    version: &str,
    choices: &Choices,
) -> Result<Solution, BackendError> {
    let first = resolve_change_commit_for_mutation(&repo, version)?;
    let targets = repo
        .resolve_change_id(first.change_id())
        .block_on()
        .map_err(snapshot_err)?
        .filter(|t| t.is_divergent())
        .ok_or_else(|| mutation_err("The selected change is no longer divergent."))?;
    let mut copies = vec![first.clone()];
    for (_, id) in targets.visible_with_offsets() {
        if id != first.id() {
            copies.push(repo.store().get_commit(id).map_err(snapshot_err)?);
        }
    }
    copies[1..].sort_by(|a, b| a.id().cmp(b.id()));
    for commit in &copies {
        check_mutable(workspace, repo.as_ref(), commit, &commit.id().hex())?;
    }
    let graph = TruncatedEvolutionGraph::new(repo.clone(), copies)
        .block_on()
        .map_err(mutation_err)?;
    let viable = converge::remove_descendants(&repo, graph.divergent_commit_ids())
        .block_on()
        .map_err(mutation_err)?;
    let version = |id: &Option<String>| {
        id.as_ref()
            .map(|id| {
                graph
                    .divergent_commits()
                    .iter()
                    .find(|c| c.id().hex() == *id)
                    .ok_or_else(|| mutation_err("Choose a visible copy of this change."))
            })
            .transpose()
    };
    let author = version(&choices.author)?.map(|c| c.author().clone());
    let parents = version(&choices.parents)?
        .map(|c| {
            if !viable.contains(c.id()) {
                return Err(mutation_err(
                    "Those parents depend on a copy being replaced.",
                ));
            }
            Ok(c.parent_ids().to_vec())
        })
        .transpose()?;
    let description = choices.description.as_deref().map(complete_newline);
    // If the chosen contents come from a different base, reapply only
    // that version's edits. A wholesale checkout could silently discard
    // unrelated work on the chosen parents.
    let contents = version(&choices.contents)?;
    let tree = contents.map(|c| TreeIdsAndLabels::new(c.tree()));
    let mut result = converge::converge_change(&graph, author, description, parents, tree)
        .block_on()
        .map_err(mutation_err)?;
    if let (Some(copy), ConvergedAttribute::Solved(parents)) = (contents, &result.parents) {
        if parents != copy.parent_ids() {
            let new = parents
                .iter()
                .map(|p| repo.store().get_commit(p))
                .collect::<Result<Vec<_>, _>>()
                .map_err(snapshot_err)?;
            let onto = merge_commit_trees(repo.as_ref(), &new)
                .block_on()
                .map_err(snapshot_err)?;
            let base = copy
                .parent_tree(repo.index())
                .block_on()
                .map_err(snapshot_err)?;
            let tree = MergedTree::merge(Merge::from_vec(vec![
                (onto, "chosen parents".into()),
                (base, "previous parents".into()),
                (copy.tree(), "chosen version".into()),
            ]))
            .block_on()
            .map_err(mutation_err)?;
            result.tree = Some(TreeIdsAndLabels::new(tree));
        }
    }
    Ok(Solution {
        graph,
        viable,
        result,
    })
}

fn author(s: &Signature) -> String {
    format!("{} <{}>", s.name, s.email)
}

fn parent_names(repo: &dyn Repo, parents: &[CommitId]) -> Vec<String> {
    parents.iter().map(|p| short_commit_id(repo, p)).collect()
}

pub(super) fn preview(
    workspace: &Workspace,
    repo: Arc<ReadonlyRepo>,
    version: &str,
    choices: &Choices,
) -> Result<Preview, BackendError> {
    let Solution {
        graph,
        viable,
        result,
    } = solution(workspace, repo.clone(), version, choices)?;
    let copies = graph.divergent_commits();
    let versions = copies
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let (paths, more_paths) = if i == 0 {
                (vec![], 0)
            } else {
                differing_paths(&copies[0].tree(), &c.tree())
            };
            Version {
                commit_id: c.id().hex(),
                author: author(c.author()),
                description: c.description().trim_end_matches('\n').to_owned(),
                parents: parent_names(repo.as_ref(), c.parent_ids()),
                parents_available: viable.contains(c.id()),
                paths,
                more_paths,
            }
        })
        .collect();
    let selected = RevsetExpression::commits(graph.divergent_commit_ids().clone());
    let affected: Vec<CommitId> = all_revisions(selected.descendants(), repo.as_ref())?;
    let descendants = affected
        .iter()
        .filter(|id| !graph.divergent_commit_ids().contains(id))
        .map(|id| display_id_of(repo.as_ref(), id))
        .collect::<Result<_, _>>()?;
    let affected: HashSet<_> = affected.into_iter().collect();
    let bookmarks = repo
        .view()
        .local_bookmarks()
        .filter(|(_, target)| target.present_adds().any(|id| affected.contains(id)))
        .map(|(n, _)| n.as_str().to_owned())
        .collect();
    let workspaces = repo
        .view()
        .wc_commit_ids()
        .iter()
        .filter(|(_, id)| affected.contains(*id))
        .map(|(n, _)| n.as_str().to_owned())
        .collect();
    let mut conflicts = vec![];
    if let Some(tree) = result.tree {
        let tree = tree.to_merged_tree(repo.store());
        for (path, value) in blocking_iter(tree.conflicts()) {
            value.map_err(snapshot_err)?;
            conflicts.push(path.as_internal_file_string().to_owned());
        }
    }
    Ok(Preview {
        operation_id: short_operation_id(repo.op_id()),
        change_id: short_change_id(repo.as_ref(), &copies[0]),
        versions,
        choices: choices.clone(),
        author: solved(result.author).map(|s| author(&s)),
        description: solved(result.description).map(|d| d.trim_end_matches('\n').to_owned()),
        parents: solved(result.parents).map(|p| parent_names(repo.as_ref(), &p)),
        conflicts,
        descendants,
        bookmarks,
        workspaces,
    })
}

pub(super) fn apply(
    workspace: &mut Workspace,
    repo: Arc<ReadonlyRepo>,
    version: &str,
    choices: &Choices,
) -> Result<MutationOutcome, BackendError> {
    let Solution { graph, result, .. } = solution(workspace, repo.clone(), version, choices)?;
    let (Some(author), Some(description), Some(parents), Some(tree)) = (
        solved(result.author),
        solved(result.description),
        solved(result.parents),
        result.tree,
    ) else {
        return Err(mutation_err(
            "Choose the remaining fields before converging.",
        ));
    };
    let mut tx = repo.start_transaction();
    let (successor, count) = converge::apply_solution(
        author,
        description,
        parents,
        tree,
        graph.change_id().clone(),
        graph.divergent_commit_ids(),
        tx.repo_mut(),
    )
    .block_on()
    .map_err(mutation_err)?;
    let after = finish_mutation(
        workspace,
        &repo,
        tx,
        format!("converge change {}", graph.change_id().reverse_hex()),
    )?;
    let id = display_id_of(after.as_ref(), successor.id())?;
    Ok(MutationOutcome {
        operation_id: Some(short_operation_id(after.op_id())),
        summary: format!(
            "Combined {} versions of {id} and rebased {count} dependent changes",
            graph.divergent_commits().len()
        ),
        target_change: Some(id),
    })
}
