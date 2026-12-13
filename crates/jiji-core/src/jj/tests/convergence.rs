use super::*;
use crate::convergence::Choices;

#[test]
fn both_descriptions_need_a_choice_and_a_stale_or_forged_plan_cannot_run() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    build_test_repo(path);
    let backend = test_backend();
    let shared = diverge_side_commit(path);
    let snap = backend.open(path).unwrap();
    let id = &snap.nodes.iter().find(|n| n.is_divergent).unwrap().id;
    let auto = Choices::default();
    let plan = backend.preview_convergence(path, id, &auto).unwrap();
    assert_eq!(plan.versions.len(), 2);
    assert_eq!(plan.change_id, shared);
    assert!(plan.description.is_none());
    assert!(!plan.ready());
    assert!(backend
        .converge(path, id, &auto, &plan.operation_id)
        .is_err());
    let forged = Choices {
        contents: Some(snap.working_copy.clone()),
        ..auto.clone()
    };
    assert!(backend.preview_convergence(path, id, &forged).is_err());
    let keep = plan.versions[1].keep();
    assert!(backend
        .preview_convergence(path, id, &keep)
        .unwrap()
        .ready());
    backend.create_bookmark(path, "live", id).unwrap();
    assert!(matches!(
        backend.converge(path, id, &keep, &plan.operation_id),
        Err(BackendError::StalePreview)
    ));
    let choices = Choices {
        description: Some("edited by hand".into()),
        ..auto
    };
    let plan = backend.preview_convergence(path, id, &choices).unwrap();
    assert!(plan.ready());
    assert_eq!(plan.bookmarks, ["live"]);
    let outcome = backend
        .converge(path, id, &choices, &plan.operation_id)
        .unwrap();
    assert_eq!(outcome.target_change.as_deref(), Some(shared.as_str()));
    let after = backend.open(path).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
    let result = node_by_description(&after, "edited by hand");
    assert_eq!(result.id, shared);
    assert!(result.bookmarks.contains(&"live".into()));
    backend.undo(path).unwrap();
    assert_eq!(
        backend
            .open(path)
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.is_divergent)
            .count(),
        2
    );
}

#[test]
fn automatic_convergence_unites_independent_work_and_preserves_real_conflicts() {
    for overlap in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        build_test_repo(path);
        let backend = test_backend();
        let snapshot = backend.open(path).unwrap();
        let (_, repo) = backend.load_repo_at_head(path).unwrap();
        let side = resolve_change_commit(
            &repo,
            &node_by_description(&snapshot, "wip: side experiment").id,
        )
        .unwrap();
        for (ix, file) in ["a", if overlap { "a" } else { "b" }]
            .into_iter()
            .enumerate()
        {
            let mut tx = repo.start_transaction();
            let tree = file_tree(repo.store(), &[(file, format!("value {ix}\n"))]);
            let version = tx
                .repo_mut()
                .rewrite_commit(&side)
                .block_on()
                .set_tree(tree)
                .write()
                .block_on()
                .unwrap();
            if ix == 0 {
                let child = write_commit_with_tree(
                    &mut tx,
                    vec![version.id().clone()],
                    "child",
                    version.tree(),
                );
                tx.repo_mut().set_local_bookmark_target(
                    RefName::new("child"),
                    RefTarget::normal(child.id().clone()),
                );
            }
            tx.repo_mut().rebase_descendants().block_on().unwrap();
            tx.commit(format!("rewrite side {ix}")).block_on().unwrap();
        }
        let snap = backend.open(path).unwrap();
        let id = &snap.nodes.iter().find(|n| n.is_divergent).unwrap().id;
        let auto = Choices::default();
        let plan = backend.preview_convergence(path, id, &auto).unwrap();
        assert!(plan.ready());
        assert_eq!(
            plan.descendants,
            [node_by_description(&snap, "child").id.clone()]
        );
        assert_eq!(plan.bookmarks, ["child"]);
        assert_eq!(plan.conflicts, if overlap { vec!["a"] } else { vec![] });
        let keep = plan.versions[1].keep();
        assert!(backend
            .preview_convergence(path, id, &keep)
            .unwrap()
            .conflicts
            .is_empty());
        let outcome = backend
            .converge(path, id, &auto, &plan.operation_id)
            .unwrap();
        let id = outcome.target_change.unwrap();
        let diff = backend.change_diff(path, &id).unwrap();
        assert_eq!(diff.files.len(), if overlap { 1 } else { 2 });
        let after = backend.open(path).unwrap();
        assert_eq!(node_by_description(&after, "child").parents, [id]);
        assert!(after.nodes.iter().all(|n| !n.is_divergent));
        assert_eq!(!after.conflicts.is_empty(), overlap);
    }
}

#[test]
fn picking_contents_on_another_base_keeps_the_new_bases_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    build_test_repo(path);
    let backend = test_backend();
    let snapshot = backend.open(path).unwrap();
    let (_, repo) = backend.load_repo_at_head(path).unwrap();
    let side = resolve_change_commit(
        &repo,
        &node_by_description(&snapshot, "wip: side experiment").id,
    )
    .unwrap();
    for (base_file, description) in [("left", "A"), ("right", "B")] {
        let mut tx = repo.start_transaction();
        let base = write_commit_with_tree(
            &mut tx,
            side.parent_ids().to_vec(),
            base_file,
            file_tree(repo.store(), &[(base_file, "base\n")]),
        );
        let tree = file_tree(
            repo.store(),
            &[(base_file, "base\n"), (description, "edit\n")],
        );
        tx.repo_mut()
            .rewrite_commit(&side)
            .block_on()
            .set_tree(tree)
            .set_parents(vec![base.id().clone()])
            .set_description(description)
            .write()
            .block_on()
            .unwrap();
        tx.repo_mut().rebase_descendants().block_on().unwrap();
        tx.commit(format!("rebase on {base_file}"))
            .block_on()
            .unwrap();
    }
    let snap = backend.open(path).unwrap();
    let id = &node_by_description(&snap, "A").id;
    let preview = backend
        .preview_convergence(path, id, &Choices::default())
        .unwrap();
    assert!(!preview.ready());
    let choices = Choices {
        parents: Some(preview.versions[1].commit_id.clone()),
        ..preview.versions[0].keep()
    };
    let plan = backend.preview_convergence(path, id, &choices).unwrap();
    assert!(plan.ready());
    let id = backend
        .converge(path, id, &choices, &plan.operation_id)
        .unwrap()
        .target_change
        .unwrap();
    let diff = backend.change_diff(path, &id).unwrap();
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].path, "A");
    let after = backend.open(path).unwrap();
    assert_eq!(
        node_by_description(&after, "A").parents,
        [node_by_description(&after, "right").id.clone()]
    );
}
