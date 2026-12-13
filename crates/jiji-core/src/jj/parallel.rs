//! Rewrites that leave the selected pieces of work side by side.

use super::*;

impl JjBackend {
    pub(super) fn split_at(
        &self,
        path: &Path,
        change_id: &str,
        selection: &[SplitSelection],
        description: &str,
        parallel: bool,
        expected: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.begin_mutation(path, expected)?;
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
        let remainder = if parallel {
            let other = hunks::selection_side(&repo, &commit, &change_id, selection, false)?;
            if other.tree.tree_ids() == selected.parent_tree.tree_ids() {
                return Err(BackendError::MutationFailed(
                    "Leave some edits for the sibling.".into(),
                ));
            }
            other.tree
        } else {
            commit.tree()
        };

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
        // Bookmarks and the working copy follow the remainder in both
        // modes. Only the children of a parallel split inherit both.
        let parents = if parallel {
            commit.parent_ids().to_vec()
        } else {
            vec![first.id().clone()]
        };
        let second = pollster::block_on(
            tx.repo_mut()
                .rewrite_commit(&commit)
                .block_on()
                .set_parents(parents)
                .set_tree(remainder)
                .generate_new_change_id()
                .write(),
        )
        .map_err(mutation_err)?;
        tx.repo_mut()
            .set_rewritten_commit(commit.id().clone(), second.id().clone());
        if parallel {
            pollster::block_on(tx.repo_mut().transform_descendants(
                vec![commit.id().clone()],
                async |mut rewrite| {
                    rewrite.replace_parent(second.id(), [first.id(), second.id()]);
                    // Both halves together preserve the original tree,
                    // including decisions about how to combine adjacent edits.
                    rewrite.reparent().await.write().await?;
                    Ok(())
                },
            ))
            .map_err(mutation_err)?;
        }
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
            summary: if parallel {
                format!(
                    "Split {change_id} into siblings. Kept {kept}, moved the rest to {second_id}"
                )
            } else {
                format!("Split {change_id}: kept {kept}, the rest moved to {second_id}")
            },
            // Selection stays on the carved-out half — the change the user
            // just described, which keeps the change id (recomputed in case
            // the rewrite left it divergent).
            target_change: Some(first_id),
        })
    }

    pub(super) fn parallelize_at(
        &self,
        path: &Path,
        changes: &[String],
        expected: Option<&str>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.begin_mutation(path, expected)?;
        let mut selected = HashMap::new();
        for id in changes {
            let commit = resolve_change_commit_for_mutation(&repo, id)?;
            check_mutable(&workspace, repo.as_ref(), &commit, id)?;
            selected.insert(commit.id().clone(), commit);
        }
        if !selected
            .values()
            .any(|c| c.parent_ids().iter().any(|p| selected.contains_key(p)))
        {
            return Err(BackendError::MutationFailed(
                "Select at least two changes with a parent-child relationship.".into(),
            ));
        }
        let mut tx = repo.start_transaction();
        let mut bases = HashMap::<CommitId, Vec<CommitId>>::new();
        let roots = selected.keys().cloned().collect();
        // The walk visits parents first, including parents hidden by the
        // current view. Only bypass selected parents of selected commits.
        // Every other child that used to inherit a stack now merges the
        // siblings, even if it branched off in the middle.
        pollster::block_on(
            tx.repo_mut()
                .transform_descendants(roots, async |mut rewrite| {
                    let old = rewrite.old_commit();
                    let mut parents = Vec::new();
                    if selected.contains_key(old.id()) {
                        let mut seen = HashSet::new();
                        for id in old.parent_ids() {
                            let inherited = bases
                                .get(id)
                                .map_or(std::slice::from_ref(id), Vec::as_slice);
                            for p in inherited {
                                if seen.insert(p.clone()) {
                                    parents.push(p.clone());
                                }
                            }
                        }
                        bases.insert(old.id().clone(), parents.clone());
                    } else {
                        // Iterative post-order keeps the earliest changes first
                        // and avoids materializing every prefix of a deep stack.
                        let mut seen = HashSet::new();
                        let mut walk = old
                            .parent_ids()
                            .iter()
                            .rev()
                            .map(|p| (p, false))
                            .collect::<Vec<_>>();
                        while let Some((id, done)) = walk.pop() {
                            if done {
                                parents.push(id.clone());
                            } else if seen.insert(id) {
                                walk.push((id, true));
                                if let Some(parent) = selected.get(id) {
                                    walk.extend(
                                        parent
                                            .parent_ids()
                                            .iter()
                                            .rev()
                                            .filter(|p| selected.contains_key(*p))
                                            .map(|p| (p, false)),
                                    );
                                }
                            }
                        }
                    }
                    rewrite.set_new_rewritten_parents(&parents);
                    if rewrite.parents_changed() {
                        rewrite.rebase().await?.write().await?;
                    }
                    Ok(())
                }),
        )
        .map_err(mutation_err)?;
        let count = selected.len();
        let new_repo = finish_mutation(
            &mut workspace,
            &repo,
            tx,
            format!("parallelize {count} commits"),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary: format!("Parallelized {count} changes"),
            target_change: None,
        })
    }
}
