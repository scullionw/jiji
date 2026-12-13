use std::process::{Command, Output};
use jj_lib::{
    config::StackedConfig, settings::UserSettings, workspace::Workspace, ref_name::WorkspaceName,
};
use serde_json::Value;

fn run(root: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_jiji"))
        .args(["--json", "-R"])
        .arg(root.join("with spaces"))
        .arg("review")
        .args(args)
        .env("JJ_CONFIG", root.join("config.toml"))
        .env("JIJI_DATA_DIR", root.join("data"))
        .env("JIJI_OFFLINE", "1")
        .output()
        .unwrap()
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let repo = root.join("with spaces");
    std::fs::create_dir(&repo).unwrap();
    let settings =
        UserSettings::from_config_and_home_dir(StackedConfig::with_defaults(), None).unwrap();
    pollster::block_on(Workspace::init_colocated_git(
        &settings,
        &repo,
        WorkspaceName::DEFAULT,
        gix::hash::Kind::Sha1,
    ))
    .unwrap();
    std::fs::write(
        root.join("config.toml"),
        "user.name='Test'\nuser.email='test@example.invalid'\n",
    )
    .unwrap();
    std::fs::write(repo.join("one file"), "edited\n").unwrap();
    std::fs::write(repo.join("two"), "next\n").unwrap();
    dir
}

#[test]
fn reviews_are_shared_across_processes_and_split_uses_the_reviewed_commit() {
    let dir = fixture();
    let root = dir.path();
    let read = |args: &[&str]| -> Value {
        let response = run(root, args);
        assert!(
            response.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&response.stderr)
        );
        serde_json::from_slice(&response.stdout).unwrap()
    };
    let initial = read(&[]);
    let commit = initial["commit_id"].as_str().unwrap();
    assert!(commit.len() >= 40);
    let mark = read(&["mark", "one file", "--commit", commit, "--hunk", "1"]);
    assert_eq!(mark["version"], 1);
    assert_eq!(read(&["next"])["file"]["path"], "two");
    assert!(!run(root, &["mark", "two", "--if-version", "0"])
        .status
        .success());
    let note = read(&[
        "note", "two", "--agent", "lint", "-m", "why?", "--hunk", "1", "--line", "1",
    ]);
    assert_eq!(note["notes"][0]["author"], "agent:lint");
    assert_eq!(read(&["resolve", "2"])["notes"][0]["resolved"], true);
    assert!(read(&["notes", "--open"])["notes"]
        .as_array()
        .unwrap()
        .is_empty());
    assert_eq!(read(&["reopen", "2"])["notes"][0]["resolved"], false);
    assert_eq!(
        read(&["status", "--unreviewed"])["files"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        read(&["split", "--dry-run"])["selection"][0]["path"],
        "one file"
    );
    read(&["split", "--commit", commit, "-m", "Reviewed work"]);
    assert!(!run(root, &["unmark", "one file", "--commit", commit])
        .status
        .success());
    assert_eq!(
        read(&["status", "-r", "@-"])["files"][0]["path"],
        "one file"
    );
    assert_eq!(read(&["status"])["files"][0]["path"], "two");
    assert!(!root.join("with spaces/reviews").exists());
}
