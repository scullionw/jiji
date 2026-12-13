use std::sync::atomic::AtomicBool;

use super::*;

fn pinned(backend: &JjBackend, root: &Path) -> Arc<DiffSession> {
    let snapshot = backend.refresh(root).unwrap();
    backend
        .diff_session(
            root,
            &snapshot.operations[0].id,
            None,
            &snapshot.working_copy,
            false,
        )
        .unwrap()
        .unwrap()
}

#[test]
fn paths_outlive_the_old_list_limit_and_a_later_operation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    for n in 0..1200 {
        std::fs::write(root.join(format!("f{n:04}")), "before\n").unwrap();
    }
    let session = pinned(&backend, root);
    let count = session.file_count();
    assert_eq!(count, 1200);
    assert!(!session.detail().truncated);
    assert_eq!(session.path(count - 1), Some("f1199"));
    let stop = AtomicBool::new(false);
    let page = session.page(0..1, false, &stop).unwrap().unwrap();
    assert_eq!(page.files.len(), count);
    assert!(matches!(page.files[1].content, FileDiffContent::Omitted));
    assert_eq!(
        line_texts(&text_hunks(&page, "f0000")[0], DiffLineKind::Added),
        ["before"]
    );
    std::fs::write(root.join("f1199"), "after\n").unwrap();
    let updated = pinned(&backend, root);
    assert_ne!(session.commit_id(), updated.commit_id());
    for (view, text) in [(session, "before"), (updated, "after")] {
        let last = view.page(count - 1..count, false, &stop).unwrap().unwrap();
        assert_eq!(
            line_texts(&text_hunks(&last, "f1199")[0], DiffLineKind::Added),
            [text]
        );
        assert!(view
            .page(0..count, false, &AtomicBool::new(true))
            .unwrap()
            .is_none());
        assert!(view.stats(&AtomicBool::new(true)).unwrap().is_none());
    }
}

#[test]
fn dense_changes_keep_exact_counts_and_can_reopen_the_last_file() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    let text = |changed: bool| {
        (0..150)
            .map(|n| {
                format!(
                    "value {n} = {}\n",
                    if changed && n % 21 == 10 { 1 } else { 0 }
                )
            })
            .collect::<String>()
    };
    for changed in [false, true] {
        let data = text(changed);
        for n in 0..500 {
            std::fs::write(root.join(format!("f{n:03}")), &data).unwrap();
        }
        if !changed {
            let wc = backend.refresh(root).unwrap().working_copy;
            backend.new_change(root, &wc).unwrap();
        }
    }
    let view = pinned(&backend, root);
    let stop = AtomicBool::new(false);
    let diff = view.page(0..500, false, &stop).unwrap().unwrap();
    assert!(matches!(
        diff.files.last().unwrap().content,
        FileDiffContent::Omitted
    ));
    let stats = view.stats(&stop).unwrap().unwrap();
    assert_eq!(
        stats,
        vec![
            DiffStat::Text {
                added: 7,
                removed: 7
            };
            500
        ]
    );
    let last = view.page(499..500, false, &stop).unwrap().unwrap();
    assert_eq!(text_hunks(&last, "f499").len(), 7);
}

#[test]
fn a_large_text_file_is_available_by_explicit_request() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    build_test_repo(root);
    write_repo_config(root, "snapshot.max-new-file-size = \"4MiB\"\n");
    let backend = test_backend();
    let original = (0..40000)
        .map(|i| format!("pub const ORIGINAL_VALUE_{i:05}: u32 = {i:06};\n"))
        .collect::<String>();
    let file = root.join("large.rs");
    std::fs::write(&file, &original).unwrap();
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    std::fs::write(&file, original.replace("= 020000;", "= 999999;")).unwrap();
    let view = pinned(&backend, root);
    let stop = AtomicBool::new(false);
    assert!(matches!(
        view.page(0..1, false, &stop).unwrap().unwrap().files[0].content,
        FileDiffContent::TooLarge
    ));
    assert_eq!(
        view.stats(&stop).unwrap().unwrap(),
        [DiffStat::Text {
            added: 1,
            removed: 1
        }]
    );
    let expanded = view.page(0..1, true, &stop).unwrap().unwrap();
    assert_eq!(text_hunks(&expanded, "large.rs").len(), 1);
}

#[test]
fn deferred_rename_pairing_reuses_the_original_endpoints() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    for i in 0..110 {
        std::fs::write(
            root.join(format!("old-{i}")),
            format!("file {i}\n{BEFORE_RENAME}"),
        )
        .unwrap();
    }
    let base = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &base).unwrap();
    for i in 0..110 {
        std::fs::rename(root.join(format!("old-{i}")), root.join(format!("new-{i}"))).unwrap();
    }
    let initial = pinned(&backend, root);
    assert!(initial.renames_pending());
    assert_eq!(initial.file_count(), 220);
    std::fs::write(root.join("another"), "unrelated edit").unwrap();
    backend.refresh(root).unwrap();
    let paired = initial.resolve_renames().unwrap();
    assert!(!paired.renames_pending());
    assert_eq!(paired.file_count(), 110);
    assert!(paired
        .detail()
        .files
        .iter()
        .all(|f| f.status == FileStatus::Renamed));
    assert_eq!(paired.commit_id(), initial.commit_id());
}
