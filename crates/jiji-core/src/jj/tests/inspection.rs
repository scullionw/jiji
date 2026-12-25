use super::*;

#[test]
fn file_reads_prefer_names_to_id_prefixes_and_keep_explicit_ids_pinned() {
    use crate::inspect::id_revset;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let backend = test_backend();
    let first = build_colocated_repo(path, &backend);
    std::fs::write(path.join("file.txt"), "two\n").unwrap();
    let snapshot = backend.refresh(path).unwrap();
    let change = &snapshot.working_copy;
    let commit = &snapshot
        .nodes
        .iter()
        .find(|n| &n.id == change)
        .unwrap()
        .commit_id;
    backend.create_bookmark(path, change, &first).unwrap();
    let tag = crate::tags::Action::Create {
        revision: first.clone(),
    };
    backend
        .update_tag(
            path,
            commit,
            &tag,
            &backend.tags(path).unwrap().operation_id,
        )
        .unwrap();
    for name in [change, commit] {
        let read = |rev: &str| backend.file_version(path, rev, "file.txt").unwrap().bytes;
        assert_eq!(read(name), b"one\n");
        assert_eq!(read(&id_revset(name)), b"two\n");
        let list = backend.file_history(path, name, "file.txt", 10).unwrap();
        assert_eq!(list.revisions.len(), 1);
        assert_eq!(list.revisions[0].title, "first change");
    }

    // The editor pins the full commit id. A bookmark matching that id must
    // not redirect the save's editability and original-content checks.
    let pinned = backend.file_version(path, "@", "file.txt").unwrap();
    backend
        .create_bookmark(path, &pinned.key.commit_id, &first)
        .unwrap();
    let shadow = backend
        .file_version(path, &pinned.key.commit_id, "file.txt")
        .unwrap();
    assert_eq!(shadow.bytes, b"one\n");
    backend.edit_file(path, &pinned.key, "three\n").unwrap();
    assert_eq!(std::fs::read(path.join("file.txt")).unwrap(), b"three\n");
}

#[test]
fn file_comparisons_follow_a_rename_and_keep_their_pins() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let id = rename_with_edits(root, &backend);
    let list = backend.file_history(root, &id, "moved.txt", 32).unwrap();
    assert_eq!(list.revisions.len(), 3);
    assert_eq!(list.revisions[2].title, "first change");
    assert!(!list.truncated);
    assert!(
        backend
            .file_history(root, "@", "moved.txt", 1)
            .unwrap()
            .truncated
    );
    assert_eq!(list.revisions[0].from_path.as_deref(), Some("file.txt"));
    assert_eq!(list.revisions[0].status, FileStatus::Renamed);
    let first = &list.revisions[1].key;
    let a = backend
        .file_version(root, &first.commit_id, &first.path)
        .unwrap();
    assert!(!a.editable);
    assert_eq!(a.bytes, BEFORE_RENAME.as_bytes());
    let b = backend.file_version(root, "@", "moved.txt").unwrap();
    assert!(b.editable);
    let diff = compare_files(&a, &b).unwrap();
    assert_eq!(diff.files[0].renamed_from.as_deref(), Some("file.txt"));
    assert_eq!(text_hunks(&diff, "moved.txt").len(), 2);
    assert!(backend.edit_file(root, &a.key, "wrong").is_err());
    let path = root.join("moved.txt");
    backend
        .edit_file(root, &b.key, "new body\r\nlast line")
        .unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"new body\r\nlast line");
    assert!(backend.edit_file(root, &b.key, "stale").is_err());
    let pinned = backend
        .file_version(root, &b.key.commit_id, "moved.txt")
        .unwrap();
    assert_eq!(pinned.bytes, b.bytes);
    assert!(!pinned.editable);
    backend.undo(root).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b.bytes);
    let current = backend.file_version(root, "@", "moved.txt").unwrap();
    std::fs::write(&path, b"outside edit\n").unwrap();
    assert!(backend
        .edit_file(root, &current.key, "stale again")
        .is_err());
    assert_eq!(std::fs::read(&path).unwrap(), b"outside edit\n");
    assert!(backend.file_version(root, "@", "../other").is_err());
}

#[test]
fn editable_conflict_text_has_the_same_guard_and_undo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let (_, change, _) = build_conflicted_repo(root, &backend);
    let original = backend.file_version(root, &change, "notes.txt").unwrap();
    assert!(original.editable && original.conflict);
    assert!(original.text().unwrap().contains("<<<<<<<"));
    assert!(backend
        .edit_file(root, &original.key, "<<<<<<< incomplete\n")
        .is_err());
    backend
        .edit_file(root, &original.key, "resolved manually\n")
        .unwrap();
    let updated = backend.file_version(root, &change, "notes.txt").unwrap();
    assert_eq!(updated.text(), Some("resolved manually\n"));
    assert!(!updated.conflict);
    backend.undo(root).unwrap();
    assert!(
        backend
            .file_version(root, &change, "notes.txt")
            .unwrap()
            .conflict
    );
}

#[test]
fn a_typed_description_follows_file_changes_but_never_overwrites_another_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let backend = test_backend();
    build_colocated_repo(path, &backend);
    let id = backend.open(path).unwrap().working_copy;
    backend.describe(path, &id, "Base").unwrap();
    let save = |original: &str| {
        backend.edit_metadata(
            path,
            &id,
            MetadataEdit::DescribeIfUnchanged {
                original,
                text: "Typed",
            },
        )
    };
    let file = path.join("edit.txt");
    std::fs::write(&file, "outside edit").unwrap();
    assert!(save("Base").unwrap().operation_id.is_some());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "outside edit");
    backend.describe(path, &id, "From another window").unwrap();
    assert!(matches!(
        save("Typed"),
        Err(BackendError::MutationFailed(_))
    ));
    let snapshot = backend.open(path).unwrap();
    let node = snapshot.nodes.iter().find(|n| n.id == id).unwrap();
    assert_eq!(node.description, "From another window");
}

#[test]
fn a_suggested_description_cannot_be_saved_over_a_changed_file_or_message() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let backend = test_backend();
    build_colocated_repo(path, &backend);
    let id = backend.open(path).unwrap().working_copy;
    let version = || backend.review_reader(path, &id).unwrap().commit_id();
    let save = |commit: &str| {
        backend.edit_metadata(
            path,
            &id,
            MetadataEdit::DescribeVersion {
                text: "Suggested",
                commit,
            },
        )
    };
    let old = version();
    std::fs::write(path.join("edit.txt"), "new").unwrap();
    assert!(matches!(save(&old), Err(BackendError::StalePreview)));
    let open = version();
    backend.describe(path, &id, "Already described").unwrap();
    assert!(matches!(save(&open), Err(BackendError::StalePreview)));
    assert!(save(&version()).unwrap().operation_id.is_some());
}
