use super::*;
use crate::checkout::clone_into;
use std::sync::atomic::AtomicBool;

#[test]
fn clone_uses_a_new_colocated_repo_and_leaves_no_failed_destination() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::canonicalize_path(dir.path()).unwrap();
    let source = base.join("a project");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-q", "-b", "main"]);
    git(&source, &["config", "user.name", "Git User"]);
    git(&source, &["config", "user.email", "git@example.com"]);
    std::fs::write(source.join("first.md"), "hello\n").unwrap();
    git(&source, &["add", "first.md"]);
    git(&source, &["commit", "-q", "-m", "First commit"]);
    let head = git(&source, &["rev-parse", "HEAD"]);
    let backend = test_backend();
    let dest = base.join("new project");
    let attempt = |cancel| {
        clone_into(
            &backend,
            source.to_str().unwrap(),
            &dest,
            false,
            &AtomicBool::new(cancel),
        )
    };
    assert!(attempt(true).is_err());
    assert!(!dest.exists());
    assert_eq!(attempt(false).unwrap(), dest);
    let snapshot = backend.refresh(&dest).unwrap();
    assert_eq!(snapshot.git_remotes.len(), 1);
    assert!(snapshot
        .nodes
        .iter()
        .any(|n| n.description == "First commit" && head.starts_with(&n.commit_id)));
    assert_eq!(git(&dest, &["status", "--porcelain"]), "");
    assert!(attempt(false).is_err());
    assert!(!source.join(".jj").exists());
    std::fs::create_dir(source.join(".jj")).unwrap();
    std::fs::write(source.join(".jj/config.toml"), "reserved").unwrap();
    git(&source, &["add", ".jj/config.toml"]);
    git(&source, &["commit", "-q", "-m", "Reserved"]);
    let reserved = base.join("with-jj");
    let error = clone_into(
        &backend,
        source.to_str().unwrap(),
        &reserved,
        false,
        &AtomicBool::new(false),
    )
    .unwrap_err();
    assert!(error.to_string().contains("reserved"), "{error}");
    assert!(!reserved.exists());
    assert_eq!(std::fs::read_dir(&base).unwrap().count(), 2);
}

#[test]
fn pr_and_mr_checkouts_pin_the_advertisement_without_touching_the_original_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::canonicalize_path(dir.path()).unwrap();
    let repo = base.join("metro");
    std::fs::create_dir(&repo).unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    build_colocated_repo(&repo, &backend);
    add_bare_origin(&repo, bare.path());
    backend
        .push_bookmarks(&repo, &["main".into()], None)
        .unwrap();
    let main = bare_branch(bare.path(), "main").unwrap();
    let first = bare_pull_ref(bare.path(), 7, &main, "time labels");
    let stop = AtomicBool::new(false);
    std::fs::write(repo.join("pending"), "mine").unwrap();
    let before = backend.refresh(&repo).unwrap();
    let head = git(&repo, &["rev-parse", "HEAD"]);
    let refs = git(&repo, &["for-each-ref", "refs/heads", "refs/remotes"]);
    std::fs::write(repo.join(".git/FETCH_HEAD"), "preserve this").unwrap();
    let preview = |value| {
        backend
            .preview_request(&repo, value, None, false, &stop)
            .unwrap()
    };
    let old = preview("#7");
    assert_eq!(old.head, first);
    assert_eq!(old.destination, base.join("metro-pr-7"));
    let second = bare_pull_ref(bare.path(), 7, &first, "new labels");
    let run = |plan: &crate::request::Preview| {
        backend.checkout_request(
            &repo,
            plan,
            &plan.suggested_name,
            &plan.destination,
            false,
            &stop,
        )
    };
    assert!(matches!(run(&old), Err(BackendError::StalePreview)));
    assert!(!old.destination.exists());
    assert_eq!(
        before.operations[0].id,
        backend.open(&repo).unwrap().operations[0].id
    );
    let pr = preview("7");
    assert_eq!(pr.head, second);
    // A shared outer dotfiles repo does not preclude sibling workspaces.
    git(&base, &["init", "-q", "-b", "main"]);
    let other = base.join("another");
    std::fs::create_dir(&other).unwrap();
    git(&other, &["init", "-q", "-b", "main"]);
    for parent in [&repo, &other, &base.join(".git")] {
        let mut nested = pr.clone();
        nested.destination = parent.join("review");
        let error = run(&nested).unwrap_err();
        assert!(
            error.to_string().contains("outside this checkout"),
            "{error}"
        );
        assert!(!nested.destination.exists());
    }
    run(&pr).unwrap();
    assert!(run(&pr).is_err());
    let review = backend.refresh(&pr.destination).unwrap();
    assert!(review
        .nodes
        .iter()
        .any(|n| n.description == "new labels" && second.starts_with(&n.commit_id)));
    assert_eq!(git(&pr.destination, &["rev-parse", "HEAD"]), second);
    assert!(preview("pr:7").existing.contains(&pr.destination));
    git(
        bare.path(),
        &["update-ref", "refs/merge-requests/19/head", &first],
    );
    let mr = preview("!19");
    assert_eq!(mr.head, first);
    run(&mr).unwrap();
    assert_eq!(git(&mr.destination, &["rev-parse", "HEAD"]), first);
    assert!(!mr.destination.join("pending").exists());
    assert_eq!(
        std::fs::read_to_string(repo.join("pending")).unwrap(),
        "mine"
    );
    assert_eq!(
        std::fs::read_to_string(repo.join(".git/FETCH_HEAD")).unwrap(),
        "preserve this"
    );
    assert_eq!(git(&repo, &["rev-parse", "HEAD"]), head);
    assert_eq!(
        git(&repo, &["for-each-ref", "refs/heads", "refs/remotes"]),
        refs
    );
    let after = backend.refresh(&repo).unwrap();
    assert_eq!(after.working_copy, before.working_copy);
    assert_eq!(after.workspaces.len(), 3);
}
