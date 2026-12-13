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
    let pin = backend.refresh(root).unwrap();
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
    let again = backend
        .diff_session(root, &pin.operations[0].id, None, &pin.working_copy, true)
        .unwrap()
        .unwrap();
    assert!(!again.renames_pending());
    assert_eq!(again.detail(), paired.detail());
    assert!(pinned(&backend, root).renames_pending());
}

#[test]
fn cache_reuses_only_matching_immutable_content_and_respects_page_limits() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    for i in 0..24 {
        std::fs::write(root.join(format!("f{i:02}")), "a b\n".repeat(900)).unwrap();
    }
    let stop = AtomicBool::new(false);
    let session = pinned(&backend, root);
    assert_eq!(backend.diff_reads.size(), (0, 0));
    let first = session.file(0, false).unwrap();
    let last = session.file(23, false).unwrap();
    assert_eq!(backend.diff_reads.size().0, 2);
    // Even a warm file must yield to a previous file's budget.
    let page = session.page(0..24, false, &stop).unwrap().unwrap();
    assert!(matches!(
        page.files[22].content,
        FileDiffContent::Text {
            truncated: true,
            ..
        }
    ));
    assert!(matches!(page.files[23].content, FileDiffContent::Omitted));
    assert_eq!(session.file(23, false).unwrap(), last);
    let size = backend.diff_reads.size();
    assert_eq!(size.0, 23);
    assert!(size.1 > 900 * size.0);
    std::fs::write(root.join("f00"), "a   b\n".repeat(900)).unwrap();
    let next = pinned(&backend, root);
    assert_eq!(next.file(23, false).unwrap(), last);
    assert_eq!(backend.diff_reads.size(), size);
    assert_ne!(next.file(0, false).unwrap(), first);
    assert_eq!(backend.diff_reads.size().0, size.0 + 1);
    let snap = backend.refresh(root).unwrap();
    let ignored = backend
        .diff_session(root, &snap.operations[0].id, None, &snap.working_copy, true)
        .unwrap()
        .unwrap();
    ignored.file(0, false).unwrap();
    assert_eq!(backend.diff_reads.size().0, size.0 + 2);
    assert_eq!(session.file(0, false).unwrap(), first);
}

#[test]
fn moved_blocks_reach_other_pages_without_loading_hunks_twice() {
    use crate::moves::Location;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    let body = "fn total(values: &[usize]) -> usize {\n    values.iter().sum()\n}\n";
    std::fs::write(root.join("a.rs"), format!("// before\n{body}")).unwrap();
    std::fs::write(root.join("z.rs"), "// destination\n\n").unwrap();
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    std::fs::write(root.join("a.rs"), "// before\n").unwrap();
    std::fs::write(root.join("z.rs"), format!("// destination\n\n{body}")).unwrap();
    let reader = pinned(&backend, root);
    let stop = AtomicBool::new(false);
    let visible = reader.page(0..1, false, &stop).unwrap().unwrap();
    assert!(matches!(visible.files[1].content, FileDiffContent::Omitted));
    reader
        .index_moves(&visible, &AtomicBool::new(true))
        .unwrap();
    assert!(reader.moves().is_none());
    reader.index_moves(&visible, &stop).unwrap();
    let index = reader.moves().unwrap();
    let from = Location {
        file: 0,
        added: false,
        line: 2,
    };
    let to = Location {
        file: 1,
        added: true,
        line: 3,
    };
    assert_eq!(index.at(from).unwrap().other, to);
    assert_eq!(index.at(to).unwrap().other, from);
    assert_eq!(
        reader.known_stat(1),
        Some(DiffStat::Text {
            added: 3,
            removed: 0
        })
    );
}
