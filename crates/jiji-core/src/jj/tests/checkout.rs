use super::*;
use crate::checkout::clone_into;
use std::sync::atomic::AtomicBool;

#[test]
fn clone_uses_a_new_colocated_repo_and_leaves_no_failed_destination() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().canonicalize().unwrap();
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
