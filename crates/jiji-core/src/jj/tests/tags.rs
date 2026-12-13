use super::*;
use crate::tags::Action;

#[test]
fn local_tags_are_guarded_exported_and_undoable() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let backend = test_backend();
    let base = build_colocated_repo(path, &backend);
    let wc = backend.open(path).unwrap().working_copy;
    let create = Action::Create {
        revision: base.clone(),
    };
    let list = || backend.tags(path).unwrap();
    let edit = |name: &str, a: &Action| backend.update_tag(path, name, a, &list().operation_id);
    let stale = list().operation_id;
    for bad in ["", "-n", "a..b", "a.lock", "release 1", "abc//x", "bad:tag"] {
        assert!(edit(bad, &create).is_err(), "{bad}");
    }
    let name = "releases/1.0";
    edit(name, &create).unwrap();
    assert_eq!(
        git(path, &["rev-parse", &format!("refs/tags/{name}")]),
        git(path, &["rev-parse", "main"])
    );
    assert!(edit(name, &create).is_err());
    assert!(matches!(
        backend.update_tag(path, name, &Action::DeleteLocal, &stale),
        Err(BackendError::StalePreview)
    ));
    edit(
        name,
        &Action::Move {
            revision: wc.clone(),
        },
    )
    .unwrap();
    assert!(list().tags[0].local[0]
        .starts_with(&node_by_description(&backend.open(path).unwrap(), "").commit_id));
    edit(name, &Action::DeleteLocal).unwrap();
    assert!(list().tags.is_empty());
    assert!(git(path, &["tag", "--list"]).is_empty());
    backend.undo(path).unwrap();
    assert_eq!(git(path, &["tag", "--list"]), name);
}

#[test]
fn remote_deletion_holds_the_local_tag_until_every_tracked_remote_succeeds() {
    let (dir, one, two) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let path = dir.path();
    let backend = test_backend();
    let base = build_colocated_repo(path, &backend);
    add_bare_remote(path, one.path(), "alpha");
    add_bare_remote(path, two.path(), "beta");
    backend.refresh(path).unwrap();
    let list = || backend.tags(path).unwrap();
    let edit = |a: Action| backend.update_tag(path, "v1", &a, &list().operation_id);
    edit(Action::Create { revision: base }).unwrap();
    let sites = list().destinations;
    assert_eq!(sites.len(), 2);
    let mut wrong = sites[0].clone();
    wrong.address.push('x');
    assert!(matches!(
        edit(Action::Publish(wrong)),
        Err(BackendError::StalePreview)
    ));
    for dest in sites.clone() {
        edit(Action::Publish(dest.clone())).unwrap();
        assert!(edit(Action::Publish(dest)).is_err());
    }
    assert_eq!(list().tracked(&list().tags[0]).unwrap(), sites);
    assert!(edit(Action::DeletePublished(sites[..1].to_vec())).is_err());
    // A tag moved outside jj must never be removed by the old lease.
    let elsewhere = bare_commit(
        two.path(),
        "changed",
        &git(two.path(), &["rev-parse", "refs/tags/v1"]),
        "advance",
    );
    git(two.path(), &["update-ref", "refs/tags/v1", &elsewhere]);
    let err = edit(Action::DeletePublished(sites.clone())).unwrap_err();
    assert!(err.to_string().contains("alpha"), "{err}");
    assert_eq!(git(path, &["tag", "--list"]), "v1");
    assert_eq!(git(two.path(), &["rev-parse", "refs/tags/v1"]), elsewhere);
    assert!(git(one.path(), &["tag", "--list"]).is_empty());
    assert_eq!(list().tracked(&list().tags[0]).unwrap(), sites[1..]);
}

#[test]
fn tag_publish_honors_private_commits_and_deletion_tracks_the_actual_git_ref() {
    let dir = tempfile::tempdir().unwrap();
    let remote = tempfile::tempdir().unwrap();
    let path = dir.path();
    let backend = test_backend();
    let first = build_colocated_repo(path, &backend);
    add_bare_origin(path, remote.path());
    backend.refresh(path).unwrap();
    let edit = |a: Action| {
        backend.update_tag(
            path,
            "release",
            &a,
            &backend.tags(path).unwrap().operation_id,
        )
    };
    edit(Action::Create { revision: first }).unwrap();
    let destination = backend.tags(path).unwrap().destinations.remove(0);
    let user = "user.name='Test User'\nuser.email='test@example.com'\n";
    write_repo_config(path, &format!("{user}git.private-commits='main'\n"));
    assert!(edit(Action::Publish(destination.clone()))
        .unwrap_err()
        .to_string()
        .contains("private"));
    assert!(git(remote.path(), &["tag", "-l"]).is_empty());
    write_repo_config(path, user);
    edit(Action::Publish(destination.clone())).unwrap();
    assert_eq!(git(remote.path(), &["tag", "-l"]), "release");
    edit(Action::DeletePublished(vec![destination])).unwrap();
    assert!(git(remote.path(), &["tag", "-l"]).is_empty());
    assert!(git(path, &["tag", "-l"]).is_empty());
    backend.refresh(path).unwrap();
    assert!(backend.tags(path).unwrap().tags.is_empty());
}

#[test]
fn moving_an_annotated_tag_doesnt_downgrade_it_to_a_lightweight_tag() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let backend = test_backend();
    build_colocated_repo(path, &backend);
    git(
        path,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "tag",
            "-a",
            "v1",
            "main",
            "-m",
            "notes",
        ],
    );
    let wc = backend.refresh(path).unwrap().working_copy;
    let list = backend.tags(path).unwrap();
    let error = backend
        .update_tag(
            path,
            "v1",
            &Action::Move { revision: wc },
            &list.operation_id,
        )
        .unwrap_err();
    assert!(error.to_string().contains("annotated"), "{error}");
    assert_eq!(git(path, &["cat-file", "-t", "refs/tags/v1"]), "tag");
}
