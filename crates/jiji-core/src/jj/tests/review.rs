use super::*;
use std::sync::atomic::AtomicBool;
use crate::review::{
    Action, Actor, Anchor, Document, Edit, NoteState, ReviewStore, Side, Status, HUMAN,
};

fn document(backend: &JjBackend, root: &Path) -> Document {
    backend
        .review_reader(root, "@")
        .unwrap()
        .review_document(&AtomicBool::new(false))
        .unwrap()
        .unwrap()
}

fn mark(path: &str, hunk: Option<usize>, reviewed: bool) -> Action {
    Action::Mark {
        path: path.into(),
        hunk,
        reviewed,
    }
}

fn edit(status: &Status, action: Action) -> Edit {
    Edit {
        commit_id: status.commit_id.clone(),
        version: status.version,
        actor: Actor::Human,
        action,
    }
}

#[test]
fn review_follows_only_exact_unchanged_hunks_and_splits_the_rest() {
    let data = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    let text = |changed: bool, more: bool| {
        (1..=90)
            .map(|i| {
                if changed && [10, 30, 50, 70].contains(&i) {
                    if more && i == 30 {
                        return "replaced again\nextra\n".to_string();
                    }
                    format!("replacement {i}\n")
                } else {
                    format!("line {i}\n")
                }
            })
            .collect::<String>()
    };
    let path = "story.txt";
    std::fs::write(root.join(path), text(false, false)).unwrap();
    let base = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &base).unwrap();
    std::fs::write(root.join(path), text(true, false)).unwrap();
    let doc = document(&backend, root);
    let store = ReviewStore::new(data.path());
    let first = store.status(&doc).unwrap();
    assert_eq!(first.files[0].hunks.len(), 4);
    let mut status = store
        .edit(&backend, "@", &doc, edit(&first, mark(path, None, true)))
        .unwrap();
    assert_eq!(status.reviewed(HUMAN), 1);
    assert!(matches!(
        store.edit(&backend, "@", &doc, edit(&first, mark(path, None, false))),
        Err(BackendError::StalePreview)
    ));
    for (hunk, line) in [(2, 30), (3, 50)] {
        let note = Action::Note {
            path: path.into(),
            body: format!("Check {line}"),
            anchor: Some(Anchor {
                hunk,
                line: Some((Side::New, line)),
            }),
        };
        status = store
            .edit(&backend, "@", &doc, edit(&status, note))
            .unwrap();
    }
    let reopened = ReviewStore::new(data.path());
    let before = reopened.status(&document(&backend, root)).unwrap();
    assert_eq!(before.reviewed(HUMAN), 1);
    assert_eq!(before.notes.len(), 2);
    std::fs::write(root.join(path), text(true, true)).unwrap();
    assert!(matches!(
        reopened.edit(&backend, "@", &doc, edit(&before, mark(path, None, false))),
        Err(BackendError::StalePreview)
    ));
    let next = document(&backend, root);
    let after = reopened.status(&next).unwrap();
    assert_ne!(before.commit_id, after.commit_id);
    assert_eq!(before.change_id, after.change_id);
    assert_eq!(after.reviewed(HUMAN), 0);
    assert_eq!(after.files[0].outdated, [HUMAN]);
    assert_eq!(
        after.files[0]
            .hunks
            .iter()
            .map(|h| !h.owners.is_empty())
            .collect::<Vec<_>>(),
        [true, false, true, true]
    );
    assert_eq!(after.notes[0].state, NoteState::Stale);
    assert_eq!(after.notes[1].state, NoteState::Moved);
    assert_eq!(
        after.notes[1].anchor.as_ref().unwrap().line,
        Some((Side::New, 51))
    );
    let selected = after.selection(HUMAN, false);
    assert_eq!(selected.len(), 1);
    assert_eq!(selected[0].hunks.as_ref().unwrap().len(), 1);
    assert_eq!(
        after.selection(HUMAN, true)[0]
            .hunks
            .as_ref()
            .unwrap()
            .len(),
        3
    );
    backend
        .split_change(root, &after.change_id, &selected, "Needs attention")
        .unwrap();
    let carved = backend.change_diff(root, &after.change_id).unwrap();
    assert_eq!(
        line_texts(&text_hunks(&carved, path)[0], DiffLineKind::Added),
        ["replaced again", "extra"]
    );
}

#[test]
fn review_agents_have_separate_marks_and_cannot_resolve_a_human_note() {
    let data = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    let path = "drawing.bin";
    std::fs::write(root.join(path), b"abc\0").unwrap();
    let doc = document(&backend, root);
    let store = ReviewStore::new(data.path());
    let human = store.status(&doc).unwrap();
    assert!(human.files[0].hunks.is_empty());
    let feedback = Action::Note {
        path: path.into(),
        anchor: None,
        body: "Please inspect".into(),
    };
    let status = store
        .edit(&backend, "@", &doc, edit(&human, feedback))
        .unwrap();
    let mut agent = edit(&status, mark(path, None, true));
    agent.actor = Actor::Agent("linters".into());
    let status = store.edit(&backend, "@", &doc, agent).unwrap();
    assert_eq!(status.reviewed(HUMAN), 0);
    assert_eq!(status.reviewed("agent:linters"), 1);
    let resolve = edit(
        &status,
        Action::Resolve {
            id: status.notes[0].id,
            resolved: true,
        },
    );
    assert!(store
        .edit(
            &backend,
            "@",
            &doc,
            Edit {
                actor: Actor::Agent("linters".into()),
                ..resolve.clone()
            }
        )
        .is_err());
    let status = store.edit(&backend, "@", &doc, resolve).unwrap();
    assert!(status.notes[0].resolved);
    std::fs::remove_file(root.join(path)).unwrap();
    let missing = store.status(&document(&backend, root)).unwrap();
    assert_eq!(missing.missing_paths, [path]);
    assert_eq!(missing.notes[0].state, NoteState::Stale);
    assert!(missing.files.is_empty());
}

#[test]
fn review_never_guesses_between_duplicate_groups_or_drops_a_final_newline() {
    let data = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    let path = "repeat.txt";
    let repeated="unique 1\na\nb\nc\nOLD\nd\ne\nf\nunique 2\na\nb\nc\nOLD\nd\ne\nf\nunique 3\n1\n2\n3\nbefore\n";
    std::fs::write(root.join(path), repeated).unwrap();
    let base = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &base).unwrap();
    let changed = repeated.replace("OLD", "NEW").replace("before", "after");
    std::fs::write(root.join(path), &changed).unwrap();
    let doc = document(&backend, root);
    let store = ReviewStore::new(data.path());
    let status = store.status(&doc).unwrap();
    assert_eq!(status.files[0].hunks.len(), 3);
    let status = store
        .edit(
            &backend,
            "@",
            &doc,
            edit(&status, mark(path, Some(1), true)),
        )
        .unwrap();
    assert_eq!(status.files[0].hunks[0].owners, [HUMAN]);
    assert!(status.files[0].hunks[1].owners.is_empty());
    let status = store
        .edit(
            &backend,
            "@",
            &doc,
            edit(&status, mark(path, Some(3), true)),
        )
        .unwrap();
    assert!(store
        .edit(
            &backend,
            "@",
            &doc,
            edit(&status, mark(path, Some(0), true))
        )
        .is_err());
    std::fs::write(root.join(path), changed.trim_end()).unwrap();
    let status = store.status(&document(&backend, root)).unwrap();
    assert!(status.files[0].hunks.iter().all(|h| h.owners.is_empty()));
    assert_eq!(status.files[0].outdated, [HUMAN]);
}

#[test]
fn oversized_reviews_track_the_full_file_even_when_hunks_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_test_repo(root);
    write_repo_config(root, "snapshot.max-new-file-size = \"4MiB\"\n");
    let data = tempfile::tempdir().unwrap();
    let store = ReviewStore::new(data.path());
    let path = "huge.txt";
    let mut content = vec![b'a'; MAX_DIFF_FILE_BYTES + 17];
    std::fs::write(root.join("first.txt"), b"small\n").unwrap();
    std::fs::write(root.join(path), &content).unwrap();
    let doc = document(&backend, root);
    let first = store.status(&doc).unwrap();
    assert_eq!(first.files.len(), 2);
    assert_eq!(first.files[0].hunks.len(), 1);
    assert_eq!(first.files[1].path, path);
    assert!(first.files[1].hunks.is_empty());
    store
        .edit(&backend, "@", &doc, edit(&first, mark(path, None, true)))
        .unwrap();
    let current = || store.status(&document(&backend, root)).unwrap();
    assert!(current().files[1].reviewed_by(HUMAN));
    *content.last_mut().unwrap() = b'z';
    std::fs::write(root.join(path), &content).unwrap();
    let changed = current();
    assert!(!changed.files[1].reviewed_by(HUMAN));
    assert_eq!(changed.files[1].outdated, [HUMAN]);
}
