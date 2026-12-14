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
fn graph_hands_off_its_repository_only_to_matching_pinned_reads() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    build_test_repo(root);
    let backend = test_backend();
    let read = &backend.diff_reads;
    let recorded = backend.open(root).unwrap();
    let path = Path::new(&recorded.repo_path);
    let op = &recorded.operations[0].id;
    let before = read.pinned(path, op).unwrap();
    assert!(Arc::ptr_eq(
        &before,
        &read.at_operation(&backend, path, op).unwrap()
    ));
    assert!(read.pinned(&root.join("other"), op).is_none());
    assert!(read.pinned(path, "missing").is_none());

    std::fs::write(root.join("after.txt"), "edited on disk\n").unwrap();
    let refreshed = backend.refresh(root).unwrap();
    let next = &refreshed.operations[0].id;
    assert_ne!(next, op);
    assert!(read.pinned(path, op).is_none());
    let after = read.pinned(path, next).unwrap();
    assert!(Arc::ptr_eq(
        &after,
        &read.at_operation(&backend, path, next).unwrap()
    ));
    // Watcher noise and reopening a tab must not replace a warm handle.
    backend.open(path).unwrap();
    backend.refresh(path).unwrap();
    assert!(Arc::ptr_eq(&after, &read.pinned(path, next).unwrap()));
    // An outstanding read of the old graph can still resolve its own pin.
    let earlier = read.at_operation(&backend, path, op).unwrap();
    assert_eq!(earlier.op_id(), before.op_id());
    assert_eq!(backend.open(path).unwrap().operations[0].id, *next);
}

#[test]
#[cfg(unix)]
fn a_workspace_alias_is_resolved_again_when_reusing_a_pin() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    let alias = links.path().join("current");
    build_test_repo(dir.path());
    std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
    let backend = test_backend();
    let snapshot = backend.open(&alias).unwrap();
    let op = &snapshot.operations[0].id;
    let first = backend.diff_reads.pinned(&alias, op).unwrap();
    let real = backend
        .diff_reads
        .pinned(&dir.path().canonicalize().unwrap(), op)
        .unwrap();
    assert!(Arc::ptr_eq(&first, &real));
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(other.path(), &alias).unwrap();
    assert!(backend.diff_reads.pinned(&alias, op).is_none());
    assert!(backend
        .diff_reads
        .at_operation(&backend, &alias, op)
        .is_err());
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
fn a_million_short_lines_have_exact_counts_and_a_bounded_preview() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    build_test_repo(root);
    write_repo_config(root, "snapshot.max-new-file-size = \"4MiB\"\n");
    let backend = test_backend();
    let mut text = vec![b'\n'; 1 << 20];
    text.extend(b"unterminated");
    std::fs::write(root.join("blank.rs"), text).unwrap();
    let view = pinned(&backend, root);
    let stop = AtomicBool::new(false);
    let before = view.stats(&stop).unwrap().unwrap();
    assert_eq!(
        before,
        [DiffStat::Text {
            added: (1 << 20) + 1,
            removed: 0
        }]
    );
    let expanded = view.page(0..1, true, &stop).unwrap().unwrap();
    let FileDiffContent::Text {
        hunks,
        truncated,
        gaps,
    } = &expanded.files[0].content
    else {
        panic!("expected an explicit text preview");
    };
    assert!(*truncated && gaps.is_empty());
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].lines.len(), 100_000);
    assert_eq!(view.stats(&stop).unwrap().unwrap(), before);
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
        FileDiffContent::TooLarge {old_size: Some(old), new_size: Some(new)} if old == original.len() as u64 && new == old
    ));
    assert_eq!(
        view.stats(&stop).unwrap().unwrap(),
        [DiffStat::Text {
            added: 1,
            removed: 1
        }]
    );
    assert!(view.has_cached_summary(0));
    let expanded = view.page(0..1, true, &stop).unwrap().unwrap();
    assert_eq!(text_hunks(&expanded, "large.rs").len(), 1);
    // A fresh backend has no totals or hunk boundaries to reuse.
    let uncached = pinned(&test_backend(), root);
    assert!(!uncached.has_cached_summary(0));
    assert_eq!(expanded, uncached.page(0..1, true, &stop).unwrap().unwrap());
}

#[test]
fn a_modified_copy_source_can_show_its_final_text_before_match_completion() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    std::fs::write(root.join("file.txt"), BEFORE_RENAME).unwrap();
    for i in 0..40 {
        std::fs::write(root.join(format!("ordinary{i:02}")), format!("{i} base\n")).unwrap();
    }
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    std::fs::write(
        root.join("file.txt"),
        BEFORE_RENAME.replace("three\n", "independent edit\n"),
    )
    .unwrap();
    std::fs::write(
        root.join("moved.txt"),
        BEFORE_RENAME.replace("two\n", "other edit\n"),
    )
    .unwrap();
    for i in 0..40 {
        std::fs::write(
            root.join(format!("ordinary{i:02}")),
            format!("{i} edited\n"),
        )
        .unwrap();
    }
    let draft = pinned(&backend, root);
    assert!(draft.renames_pending());
    assert_eq!(draft.preview_end(), 1);
    let first = draft.file(0, false).unwrap();
    assert_eq!(first.path, "file.txt");
    assert_eq!(first.status, FileStatus::Modified);
    let paired = draft.resolve_renames().unwrap();
    assert_eq!(first, paired.file(0, false).unwrap());
    let copy = paired.file(1, false).unwrap();
    assert_eq!(copy.status, FileStatus::Copied);
    assert_eq!(copy.renamed_from.as_deref(), Some("file.txt"));
    assert!(!pinned(&backend, root).renames_pending());

    // An addition in front of this modification is not a stable first
    // entry. A large matrix still defers, now without any speculative text.
    for i in 0..250 {
        std::fs::write(root.join(format!("added{i:03}")), "another copy\n").unwrap();
    }
    let unstable = pinned(&backend, root);
    assert!(unstable.renames_pending());
    assert_eq!(unstable.preview_end(), 0);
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

    // Both file numbers shift on the next operation. Off-screen runs
    // belong to content, never to the index at which it was first seen.
    std::fs::write(root.join("00"), "unrelated\n").unwrap();
    let next = pinned(&backend, root);
    assert!(next.has_cached_summary(2));
    let empty = next.page(0..0, false, &stop).unwrap().unwrap();
    next.index_moves(&empty, &stop).unwrap();
    let shifted = next.moves().unwrap();
    assert_eq!(
        shifted.at(Location { file: 1, ..from }).unwrap().other,
        Location { file: 2, ..to }
    );
    assert!(shifted.at(from).is_none());
}

#[test]
fn stats_reuse_immutable_pairs_and_separate_whitespace_modes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    for name in ["a", "b"] {
        std::fs::write(root.join(name), "one two\nthree\n").unwrap();
    }
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    std::fs::write(root.join("a"), "one   two\nthree\n").unwrap();
    std::fs::write(root.join("b"), "four\n").unwrap();
    let stop = AtomicBool::new(false);
    let first = pinned(&backend, root);
    assert!(!first.has_cached_summary(0));
    let expected = [
        DiffStat::Text {
            added: 1,
            removed: 1,
        },
        DiffStat::Text {
            added: 1,
            removed: 2,
        },
    ];
    assert_eq!(first.stats(&stop).unwrap().unwrap(), expected);
    std::fs::write(root.join("b"), "one two\nthree\nfour").unwrap();
    let next = pinned(&backend, root);
    assert!(next.has_cached_summary(0));
    assert!(!next.has_cached_summary(1));
    assert_eq!(
        next.stats(&stop).unwrap().unwrap(),
        [
            expected[0],
            DiffStat::Text {
                added: 1,
                removed: 0
            }
        ]
    );
    let snap = backend.refresh(root).unwrap();
    let ignored = backend
        .diff_session(root, &snap.operations[0].id, None, &snap.working_copy, true)
        .unwrap()
        .unwrap();
    assert!(!ignored.has_cached_summary(0));
    assert_eq!(
        ignored.stats(&stop).unwrap().unwrap()[0],
        DiffStat::Text {
            added: 0,
            removed: 0
        }
    );
    assert_eq!(first.stats(&stop).unwrap().unwrap(), expected);
}

#[test]
fn git_file_pairs_keep_image_metadata_and_skip_oversize_blobs_before_diffing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    write_repo_config(root, "snapshot.max-new-file-size = \"20MiB\"\n");
    std::fs::write(root.join("file.txt"), "two\n").unwrap();
    std::fs::write(root.join("image.png"), b"\x89PNG\0test").unwrap();
    std::fs::write(root.join("opaque"), [1, 0, 2]).unwrap();
    std::fs::File::create(root.join("oversize"))
        .unwrap()
        .set_len((16 << 20) + 1)
        .unwrap();
    let reader = pinned(&backend, root);
    let stop = AtomicBool::new(false);
    let stats = reader.stats(&stop).unwrap().unwrap();
    assert_eq!(
        stats,
        [
            DiffStat::Text {
                added: 1,
                removed: 1
            },
            DiffStat::Binary,
            DiffStat::Binary,
            DiffStat::Unavailable
        ]
    );
    let diff = reader.page(0..4, true, &stop).unwrap().unwrap();
    assert_eq!(text_hunks(&diff, "file.txt").len(), 1);
    assert!(
        matches!(&diff.files[1].content, FileDiffContent::Image {old:None,new:Some(side)}
        if side.size == 9 && side.mime == "image/png" && side.data.is_some())
    );
    assert!(matches!(
        &diff.files[2].content,
        FileDiffContent::Binary {
            old_size: None,
            new_size: Some(3)
        }
    ));
    assert_eq!(
        diff.files[3].content,
        FileDiffContent::TooLarge {
            old_size: None,
            new_size: Some((16 << 20) + 1)
        }
    );
    // Keep the second size even when the first header alone rules out a
    // preview. A large image extension alone is no proof of binary data.
    let wc = backend.open(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    std::fs::write(root.join("oversize"), b"tiny").unwrap();
    std::fs::File::create(root.join("image.png"))
        .unwrap()
        .set_len((17 << 20) + 2)
        .unwrap();
    let reader = pinned(&backend, root);
    let diff = reader.page(0..2, false, &stop).unwrap().unwrap();
    assert_eq!(
        diff.files[0].content,
        FileDiffContent::TooLarge {
            old_size: Some(9),
            new_size: Some((17 << 20) + 2)
        }
    );
    assert_eq!(
        diff.files[1].content,
        FileDiffContent::TooLarge {
            old_size: Some((16 << 20) + 1),
            new_size: Some(4)
        }
    );
    let old_helper: FileDiffContent = serde_json::from_str(r#"{"kind":"tooLarge"}"#).unwrap();
    assert!(matches!(
        old_helper,
        FileDiffContent::TooLarge {
            old_size: None,
            new_size: None
        }
    ));
}

#[test]
fn an_image_pair_that_only_fits_on_a_new_page_waits_for_both_sides() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    write_repo_config(root, "snapshot.max-new-file-size = \"20MiB\"\n");
    // A pair needs 10 MiB. In a 16 MiB window, only the old side
    // of the second file would fit alongside the first pair.
    let images = |bytes| {
        for name in ["a.png", "b.png"] {
            let file = std::fs::File::create(root.join(name)).unwrap();
            file.set_len(bytes).unwrap();
        }
    };
    images(5 << 20);
    let before = backend.refresh(root).unwrap();
    backend.new_change(root, &before.working_copy).unwrap();
    images((5 << 20) + 1);
    std::fs::File::create(root.join("c.png"))
        .unwrap()
        .set_len(9 << 20)
        .unwrap();
    std::fs::write(root.join("d.txt"), "final row\n").unwrap();
    let reader = pinned(&backend, root);
    let cancel = AtomicBool::new(false);
    let paired = |file: &FileDiff| {
        matches!(&file.content,
            FileDiffContent::Image { old: Some(old), new: Some(new) }
            if old.data.is_some() && new.data.is_some()
        )
    };
    let first = reader.page(0..4, false, &cancel).unwrap().unwrap();
    assert!(paired(&first.files[0]));
    assert!(first.files[1..]
        .iter()
        .all(|file| matches!(file.content, FileDiffContent::Omitted)));
    drop(first);

    let second = reader.page(1..4, false, &cancel).unwrap().unwrap();
    assert!(paired(&second.files[1]));
    // A side over the per-file limit has no retry, even on a fresh page.
    assert!(
        matches!(&second.files[2].content, FileDiffContent::Image { new: Some(new), .. }
        if new.data.is_none() && new.size == 9 << 20)
    );
    assert!(matches!(
        second.files[3].content,
        FileDiffContent::Text { .. }
    ));
    drop(second);

    // A consumer without paging still gets the original metadata.
    let flat = reader.full().unwrap();
    assert!(matches!(&flat.files[1].content,
        FileDiffContent::Image { old: Some(old), new: Some(new) }
        if old.data.is_some() && new.data.is_none()));
}

#[test]
fn cold_and_warm_scans_preserve_the_same_move_across_worker_batches() {
    use crate::moves::Location;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    let body = "fn cost(a: usize) -> usize {\n    a * 42\n}\n";
    for i in 0..80 {
        let text = format!("// current {i}\n{}", if i == 1 { body } else { "" });
        std::fs::write(root.join(format!("f{i:02}")), text).unwrap();
    }
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    for i in 0..80 {
        let text = format!("// new {i}\n{}", if i == 78 { body } else { "" });
        std::fs::write(root.join(format!("f{i:02}")), text).unwrap();
    }
    let stop = AtomicBool::new(false);
    let from = Location {
        file: 1,
        added: false,
        line: 2,
    };
    let to = Location {
        file: 78,
        added: true,
        line: 2,
    };
    for warm in [false, true] {
        let reader = pinned(&backend, root);
        assert_eq!(reader.has_cached_summary(1), warm);
        let empty = reader.page(0..0, false, &stop).unwrap().unwrap();
        reader.index_moves(&empty, &stop).unwrap();
        let moves = reader.moves().unwrap();
        assert_eq!(moves.at(from).unwrap().other, to);
        assert_eq!(moves.at(to).unwrap().other, from);
        for (i, stat) in reader
            .stats(&stop)
            .unwrap()
            .unwrap()
            .into_iter()
            .enumerate()
        {
            assert_eq!(
                stat,
                DiffStat::Text {
                    added: if i == 78 { 4 } else { 1 },
                    removed: if i == 1 { 4 } else { 1 }
                }
            );
        }
    }
}

#[test]
fn sparse_edited_renames_agree_with_the_full_backend_including_ties_and_repeated_lines() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    let (old, new) = (root.join("old"), root.join("new"));
    std::fs::create_dir(&old).unwrap();
    let body = |i: usize, edited: bool| {
        // Disjoint groups, two plausible sources within many groups, a
        // final unterminated line and exact matches at the 50% boundary.
        let group = i / 4;
        if i < 3 {
            let retained = 49 + i;
            let shared = format!("{i:0width$}\n", width = retained - 1);
            let extra = if edited { "n" } else { "o" };
            return shared + &extra.repeat(100 - retained);
        }
        let mut s = String::new();
        for n in 0..12 {
            let line = match i % 4 {
                0 | 1 if n < 9 => format!("same group {group:04} {n:02}"),
                2 if n < 6 => format!("shared part {i:03} {n:02}"),
                3 if n < 8 => format!("repeated line {group:04}"),
                _ => format!(
                    "{} item {i:04} {n:02}",
                    if edited { "after" } else { "prior" }
                ),
            };
            s.push_str(&line);
            if n != 11 {
                s.push_str(if group.is_multiple_of(2) {
                    "\n"
                } else {
                    "\r\n"
                });
            }
        }
        s
    };
    for i in 0..112 {
        std::fs::write(old.join(format!("pair{i:03}.txt")), body(i, false)).unwrap();
    }
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    std::fs::rename(&old, &new).unwrap();
    for i in 0..112 {
        std::fs::write(new.join(format!("pair{i:03}.txt")), body(i, true)).unwrap();
    }
    let draft = pinned(&backend, root);
    assert!(draft.renames_pending());
    let stopped = AtomicBool::new(true);
    assert!(draft.resolve_with_cancel(&stopped).unwrap().is_none());
    // Cancelling a press does not consume the shared draft or cache a
    // partial match. A later selection can resolve all of the same pairs.
    let resolved = draft
        .resolve_with_cancel(&AtomicBool::new(false))
        .unwrap()
        .unwrap();
    assert!(draft.resolve_with_cancel(&stopped).unwrap().is_none());
    assert!(draft.review_document(&stopped).unwrap().is_none());
    assert_eq!(resolved.detail(), draft.full_pairing_for_test(true));
    assert!(
        resolved
            .detail()
            .files
            .iter()
            .filter(|f| f.status == FileStatus::Renamed)
            .count()
            >= 80
    );

    for (i, expected) in [(0, false), (1, true), (2, true)] {
        let to = format!("new/pair{i:03}.txt");
        let detail = resolved.detail();
        let file = detail.files.iter().find(|f| f.path == to).unwrap();
        assert_eq!(file.status == FileStatus::Renamed, expected);
    }

    // One modification is enough to add possible copy sources. This
    // changes the matching problem and must take the original path.
    std::fs::write(root.join("file.txt"), "unrelated edit\n").unwrap();
    let with_sources = pinned(&backend, root);
    let normal = with_sources.resolve_renames().unwrap();
    assert_eq!(normal.detail(), with_sources.full_pairing_for_test(false));
}

#[test]
fn a_pinned_reader_survives_repacking_and_mixed_storage() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    let write = |tag: &str| {
        for i in 0..32 {
            std::fs::write(root.join(format!("item{i:02}")), format!("{tag} {i}\n")).unwrap();
        }
    };
    write("old");
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    write("new");
    let loose = pinned(&backend, root);
    let stop = AtomicBool::new(false);
    let first = loose.file(0, false).unwrap();
    // Repack the disposable fixture after the first pair has been read.
    // Remaining pairs must use the same immutable versions even though
    // the original loose files are now gone.
    git(root, &["repack", "-a", "-d", "-q"]);
    assert!(git(root, &["count-objects", "-v"])
        .lines()
        .any(|s| s == "count: 0"));
    let repacked = loose.page(0..32, false, &stop).unwrap().unwrap();
    assert_eq!(first, repacked.files[0]);
    let expected = vec![
        DiffStat::Text {
            added: 1,
            removed: 1
        };
        32
    ];
    assert_eq!(loose.stats(&stop).unwrap().unwrap(), expected);
    assert_eq!(
        pinned(&test_backend(), root)
            .page(0..32, false, &stop)
            .unwrap()
            .unwrap(),
        repacked
    );
    let wc = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &wc).unwrap();
    write("latest");
    let mixed = pinned(&backend, root);
    assert_eq!(mixed.stats(&stop).unwrap().unwrap(), expected);
    let diff = mixed.page(0..32, false, &stop).unwrap().unwrap();
    for (i, f) in diff.files.iter().enumerate() {
        let hunk = &text_hunks(&diff, &f.path)[0];
        let text = |k: usize| {
            hunk.lines[k]
                .segments
                .iter()
                .map(|s| s.text.as_str())
                .collect::<String>()
        };
        assert_eq!(text(0), format!("new {i}"));
        assert_eq!(text(1), format!("latest {i}"));
    }
}
