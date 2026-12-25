//! Reproduce each side of a jj CLI / desktop refresh race without sleeps.
use super::*;

fn repo_with_edits() -> (tempfile::TempDir, JjBackend, String) {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    build_colocated_repo(dir.path(), &backend);
    std::fs::write(dir.path().join("file.txt"), "two\n").unwrap();
    let change = backend.refresh(dir.path()).unwrap().working_copy;
    (dir, backend, change)
}

#[test]
fn refresh_cannot_import_another_writers_checkout_again() {
    let (dir, backend, change) = repo_with_edits();
    let root = dir.path();
    let (mut workspace, stale) = backend.load_repo_at_head(root).unwrap();
    // Another process commits while the reader still has the old view.
    backend.new_change(root, &change).unwrap();
    let (_, current) = backend.load_repo_at_head(root).unwrap();
    let result = sync_workspace(&mut workspace, stale);
    assert!(matches!(result, Err(BackendError::StalePreview)));
    assert_eq!(
        current.op_heads_store().get_op_heads().block_on().unwrap(),
        [current.op_id().clone()]
    );
    let wc = backend.load_workspace(root).unwrap();
    assert_eq!(wc.working_copy().operation_id(), current.op_id());
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt")).unwrap(),
        "two\n"
    );
}

#[test]
fn same_tree_does_not_permit_rewinding_a_newer_working_copy() {
    let (dir, backend, change) = repo_with_edits();
    let root = dir.path();
    let (mut workspace, stale) = backend.load_repo_at_head(root).unwrap();
    backend
        .describe(root, &change, "changed in terminal")
        .unwrap();
    let (_, current) = backend.load_repo_at_head(root).unwrap();
    let result = sync_workspace(&mut workspace, stale);
    assert!(matches!(result, Err(BackendError::StalePreview)));
    let wc = backend.load_workspace(root).unwrap();
    assert_eq!(wc.working_copy().operation_id(), current.op_id());
}

#[test]
fn a_prepared_checkout_cannot_export_or_publish_over_a_newer_operation() {
    let (dir, backend, change) = repo_with_edits();
    let root = dir.path();
    let (mut workspace, repo) = backend.load_repo_at_head(root).unwrap();
    let wc = resolve_change_commit_for_mutation(&repo, &change).unwrap();
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .check_out(DEFAULT.to_owned(), &wc)
        .block_on()
        .unwrap();

    // A terminal command advances the operation without changing any files.
    // A checkout that only checks tree equality would still succeed.
    backend.describe(root, &change, "from terminal").unwrap();
    let (_, current) = backend.load_repo_at_head(root).unwrap();
    let head = git(root, &["rev-parse", "HEAD"]);
    let result = finish_mutation(&mut workspace, &repo, tx, "new empty commit".into());
    assert!(matches!(result, Err(BackendError::StalePreview)));
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        current.op_heads_store().get_op_heads().block_on().unwrap(),
        [current.op_id().clone()]
    );
    let wc = backend.load_workspace(root).unwrap();
    assert_eq!(wc.working_copy().operation_id(), current.op_id());
}

#[test]
fn a_moved_checkout_is_refused_before_commit_even_if_the_operation_matches() {
    let (dir, backend, change) = repo_with_edits();
    let root = dir.path();
    let (mut workspace, repo) = backend.load_repo_at_head(root).unwrap();
    let wc = resolve_change_commit_for_mutation(&repo, &change).unwrap();
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .check_out(DEFAULT.to_owned(), &wc)
        .block_on()
        .unwrap();
    let empty = repo.store().root_commit().block_on();
    workspace
        .check_out(repo.op_id().clone(), None, &empty)
        .block_on()
        .unwrap();
    let head = git(root, &["rev-parse", "HEAD"]);
    let result = finish_mutation(&mut workspace, &repo, tx, "new empty commit".into());
    assert!(matches!(result, Err(BackendError::StalePreview)));
    assert_eq!(git(root, &["rev-parse", "HEAD"]), head);
    assert!(!root.join("file.txt").exists());
    assert_eq!(
        repo.op_heads_store().get_op_heads().block_on().unwrap(),
        [repo.op_id().clone()]
    );
}

#[test]
fn losing_the_race_at_publication_discards_the_prepared_operation() {
    let (dir, backend, _) = repo_with_edits();
    let (_, repo) = backend.load_repo_at_head(dir.path()).unwrap();
    let mut prepared = repo.start_transaction();
    let root = repo.store().root_commit_id().clone();
    write_commit(&mut prepared, vec![root.clone()], "discard this import");
    let mut other = repo.start_transaction();
    write_commit(&mut other, vec![root], "independent command");
    let current = other.commit("terminal write").block_on().unwrap();
    let result = sync::publish(&repo, prepared, "import git head");
    assert!(matches!(result, Err(BackendError::StalePreview)));
    assert_eq!(
        repo.op_heads_store().get_op_heads().block_on().unwrap(),
        [current.op_id().clone()]
    );
}

#[test]
fn an_export_before_operation_publication_is_not_a_plain_git_checkout() {
    let (dir, backend, change) = repo_with_edits();
    let root = dir.path();
    git(root, &["config", "core.logAllRefUpdates", "true"]);
    let (mut workspace, repo) = backend.load_repo_at_head(root).unwrap();
    let wc = resolve_change_commit_for_mutation(&repo, &change).unwrap();
    let mut tx = repo.start_transaction();
    let next = tx
        .repo_mut()
        .check_out(DEFAULT.to_owned(), &wc)
        .block_on()
        .unwrap();
    git::reset_head(tx.repo_mut(), DEFAULT, root, (Some(&wc), &next))
        .block_on()
        .unwrap();
    assert_eq!(git(root, &["rev-parse", "HEAD"]), wc.id().hex());
    // A watcher sees Git HEAD before jj has published the operation or
    // updated the checkout. It must not create a second working copy.
    let view = backend.graph_snapshot(root, None, 0, true).unwrap();
    assert_eq!(view.working_copy, change);
    assert!(matches!(
        backend.refresh(root),
        Err(BackendError::StalePreview)
    ));
    assert_eq!(
        repo.op_heads_store().get_op_heads().block_on().unwrap(),
        [repo.op_id().clone()]
    );
    assert!(matches!(
        backend.begin_mutation(root, None),
        Err(BackendError::StalePreview)
    ));
    let updated = tx.commit("terminal commit").block_on().unwrap();
    workspace
        .check_out(updated.op_id().clone(), Some(&wc.tree()), &next)
        .block_on()
        .unwrap();
    let view = backend.refresh(root).unwrap();
    assert_eq!(view.working_copy, short_change_id(updated.as_ref(), &next));
    assert_eq!(view.operations[0].description, "terminal commit");
    assert_eq!(
        updated.op_heads_store().get_op_heads().block_on().unwrap(),
        [updated.op_id().clone()]
    );
}

#[test]
fn a_move_onto_the_root_is_also_an_export() {
    let (dir, backend, change) = repo_with_edits();
    let root = dir.path();
    let (_, repo) = backend.load_repo_at_head(root).unwrap();
    let wc = resolve_change_commit_for_mutation(&repo, &change).unwrap();
    let mut tx = repo.start_transaction();
    let root_commit = repo.store().root_commit().block_on();
    let next = tx
        .repo_mut()
        .check_out(DEFAULT.to_owned(), &root_commit)
        .block_on()
        .unwrap();
    git::reset_head(tx.repo_mut(), DEFAULT, root, (Some(&wc), &next))
        .block_on()
        .unwrap();
    assert_eq!(git(root, &["symbolic-ref", "HEAD"]), "refs/jj/root");
    assert!(matches!(
        backend.refresh(root),
        Err(BackendError::StalePreview)
    ));
    assert_eq!(backend.open(root).unwrap().working_copy, change);
}

#[test]
fn an_interrupted_export_does_not_permanently_block_sync() {
    let (dir, backend, change) = repo_with_edits();
    let root = dir.path();
    git(root, &["config", "core.logAllRefUpdates", "true"]);
    let (_, repo) = backend.load_repo_at_head(root).unwrap();
    let wc = resolve_change_commit_for_mutation(&repo, &change).unwrap();
    let mut tx = repo.start_transaction();
    let next = tx
        .repo_mut()
        .check_out(DEFAULT.to_owned(), &wc)
        .block_on()
        .unwrap();
    git::reset_head(tx.repo_mut(), DEFAULT, root, (Some(&wc), &next))
        .block_on()
        .unwrap();
    drop(tx);
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(120);
    std::fs::File::options()
        .write(true)
        .open(root.join(".git/HEAD"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    let view = backend.refresh(root).unwrap();
    assert_eq!(view.operations[0].description, "import git head");
    assert_eq!(git(root, &["rev-parse", "HEAD"]), wc.id().hex());
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt")).unwrap(),
        "two\n"
    );
}
