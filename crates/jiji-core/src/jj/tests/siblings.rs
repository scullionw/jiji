use super::*;

fn fixture() -> (tempfile::TempDir, JjBackend) {
    let dir = tempfile::tempdir().unwrap();
    pollster::block_on(Workspace::init_simple(
        &test_settings(),
        dir.path(),
        DEFAULT,
    ))
    .unwrap();
    (dir, test_backend())
}

fn edit(backend: &JjBackend, path: &Path, file: &str, text: &str) -> String {
    std::fs::write(path.join(file), text).unwrap();
    backend.refresh(path).unwrap().working_copy
}

fn paths(backend: &JjBackend, path: &Path, change: &str) -> Vec<String> {
    backend
        .change_detail(path, change)
        .unwrap()
        .files
        .into_iter()
        .map(|f| f.path)
        .collect()
}

#[test]
fn sibling_split_moves_the_bookmark_and_workspace_and_splices_complementary_lines() {
    let (dir, backend) = fixture();
    let path = dir.path();
    let original = edit(&backend, path, "lines", "one\ntwo\nthree\n");
    let diff = backend.change_diff(path, &original).unwrap();
    let pick = [SplitSelection {
        path: "lines".into(),
        hunks: Some(vec![hunk_lines(&text_hunks(&diff, "lines")[0], &[1])]),
    }];
    let stale = backend.open(path).unwrap().operations[0].id.clone();
    backend.create_bookmark(path, "topic", &original).unwrap();
    assert!(backend
        .split_siblings(path, &original, &pick, "two", Some(&stale))
        .is_err());
    let op = backend.open(path).unwrap().operations[0].id.clone();
    backend
        .split_siblings(path, &original, &pick, "two", Some(&op))
        .unwrap();
    let after = backend.open(path).unwrap();
    let selected = node_by_description(&after, "two");
    let remaining = after
        .nodes
        .iter()
        .find(|n| n.id == after.working_copy)
        .unwrap();
    assert_eq!(original, selected.id);
    assert_ne!(original, remaining.id);
    assert_eq!(remaining.parents, selected.parents);
    assert!(remaining.bookmarks.contains(&"topic".into()));
    assert_eq!(
        std::fs::read_to_string(path.join("lines")).unwrap(),
        "one\nthree\n"
    );
    let diff = backend.change_diff(path, &original).unwrap();
    assert_eq!(
        line_texts(&text_hunks(&diff, "lines")[0], DiffLineKind::Added),
        ["two"]
    );
    assert_workspace_fresh(path);
    backend.undo(path).unwrap();
    assert_eq!(
        std::fs::read_to_string(path.join("lines")).unwrap(),
        "one\ntwo\nthree\n"
    );
    assert_eq!(backend.open(path).unwrap().working_copy, original);
}

#[test]
fn sibling_split_in_the_middle_makes_its_child_a_merge() {
    let (dir, backend) = fixture();
    let path = dir.path();
    edit(&backend, path, "first", "one\n");
    let id = edit(&backend, path, "remaining", "two\n");
    backend.create_bookmark(path, "here", &id).unwrap();
    backend.new_change(path, &id).unwrap();
    let top = edit(&backend, path, "top", "three\n");
    backend
        .split_siblings(
            path,
            &id,
            &[SplitSelection::whole("first")],
            "checked",
            None,
        )
        .unwrap();
    let after = backend.open(path).unwrap();
    let remaining = after
        .nodes
        .iter()
        .find(|n| n.bookmarks.contains(&"here".into()))
        .unwrap();
    let child = after.nodes.iter().find(|n| n.id == top).unwrap();
    assert_eq!(child.parents, [id.clone(), remaining.id.clone()]);
    assert_eq!(paths(&backend, path, &top), ["top"]);
    assert_eq!(paths(&backend, path, &id), ["first"]);
    assert_eq!(paths(&backend, path, &remaining.id), ["remaining"]);
    for name in ["first", "remaining", "top"] {
        assert!(path.join(name).exists());
    }
    assert_workspace_fresh(path);
}

#[test]
fn parallelize_preserves_outside_ancestry_and_individual_changes_in_any_order() {
    let (dir, backend) = fixture();
    let path = dir.path();
    let a = edit(&backend, path, "a", "a\n");
    backend.new_change(path, &a).unwrap();
    let b = edit(&backend, path, "b", "b\n");
    backend.new_change(path, &b).unwrap();
    let c = edit(&backend, path, "c", "c\n");
    backend.new_change(path, &c).unwrap();
    let d = edit(&backend, path, "d", "d\n");
    let changes = [a.clone(), c.clone(), b.clone()];
    let op = backend.open(path).unwrap().operations[0].id.clone();
    assert!(backend.parallelize(path, &changes[..2], None).is_err());
    backend.create_bookmark(path, "topic", &b).unwrap();
    assert!(backend.parallelize(path, &changes, Some(&op)).is_err());
    let op = backend.open(path).unwrap().operations[0].id.clone();
    backend.parallelize(path, &changes, Some(&op)).unwrap();
    let after = backend.open(path).unwrap();
    let node = |id: &str| after.nodes.iter().find(|n| n.id == id).unwrap();
    assert_eq!(node(&a).parents, node(&b).parents);
    assert_eq!(node(&a).parents, node(&c).parents);
    assert!(node(&b).bookmarks.contains(&"topic".into()));
    assert_eq!(node(&d).parents, [a.clone(), b.clone(), c.clone()]);
    for (id, file) in [(&a, "a"), (&b, "b"), (&c, "c"), (&d, "d")] {
        assert_eq!(paths(&backend, path, id), [file]);
        assert!(path.join(file).exists());
    }
    assert_workspace_fresh(path);
    backend.undo(path).unwrap();
    let after = backend.open(path).unwrap();
    assert_eq!(after.nodes.iter().find(|n| n.id == d).unwrap().parents, [c]);
}

#[test]
#[cfg(unix)]
fn selecting_all_text_keeps_an_independent_mode_change_on_the_sibling() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, backend) = fixture();
    let path = dir.path();
    let base = edit(&backend, path, "script", "before\n");
    backend.new_change(path, &base).unwrap();
    std::fs::set_permissions(path.join("script"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let id = edit(&backend, path, "script", "after\n");
    let diff = backend.change_diff(path, &id).unwrap();
    let pick = SplitSelection {
        path: "script".into(),
        hunks: Some(vec![hunk_coords(&text_hunks(&diff, "script")[0])]),
    };
    backend
        .split_siblings(path, &id, &[pick], "text", None)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(path.join("script")).unwrap(),
        "before\n"
    );
    assert_ne!(
        std::fs::metadata(path.join("script"))
            .unwrap()
            .permissions()
            .mode()
            & 0o111,
        0
    );
}
