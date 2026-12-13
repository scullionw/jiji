use std::process::Command;

#[test]
fn standalone_help_exposes_the_public_workflow_commands() {
    let output = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    for command in [
        "hide", "unhide", "hidden", "stacks", "status", "publish", "ready", "draft", "land",
        "watch", "ship", "take-over", "give-back", "jobs", "pr", "auth", "open",
    ] {
        assert!(help.contains(command), "missing {command}");
    }
}

#[test]
fn invalid_flags_have_a_nonzero_exit_and_machine_readable_error() {
    let output = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .args(["land", "--json", "--method", "explode"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_argument");
}

#[test]
fn offline_failure_does_not_create_a_repo_or_lock_files() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .args(["stacks", "--offline", "--json", "-R"])
        .arg(dir.path())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], "not_a_jj_repo");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn command_names_take_precedence_over_same_named_directories() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("stacks")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .current_dir(dir.path())
        .arg("stacks")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8(output.stderr)
        .unwrap()
        .contains("not inside a jj repository"));
}

#[test]
fn jobs_share_desktop_progress_and_keep_legacy_watches_and_overrides_separate() {
    use jiji_forge::{prefs, AutoLandRecord, AutoLandState};
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    let data = repo.join("data");
    let legacy = repo.join(".jj/jiji/cli-autoland.json");
    let store = data.join(prefs::AUTOLAND);
    let path = repo.to_str().unwrap();
    let target =
        jiji_forge::parse_github_url("origin", "https://github.com/jiji-mock/workbench").unwrap();
    let mut state = AutoLandState::queued("topic", target.clone());
    AutoLandRecord::publish(&legacy, path, &state).unwrap();
    AutoLandRecord::publish(&legacy, path, &AutoLandState::queued("old", target)).unwrap();
    state.rounds = 3;
    AutoLandRecord::publish(&store, path, &state).unwrap();
    AutoLandRecord::publish(&store, "/unrelated", &state).unwrap();
    let jobs = |args: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_jiji"))
            .current_dir(&repo)
            .env("JIJI_DATA_DIR", &data)
            .args(["jobs", "--json"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{:?}", out.stderr);
        let result: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        serde_json::from_value::<Vec<AutoLandRecord>>(result["records"].clone()).unwrap()
    };
    let shared = jobs(&[]);
    assert_eq!(shared.len(), 2);
    assert_eq!(shared[0].state, state);
    assert!(shared[1].is_for(path, "old"));
    assert_eq!(
        jobs(&["--state-file", legacy.to_str().unwrap()])[0]
            .state
            .rounds,
        0
    );
    assert!(jobs(&["--state-file", "missing"]).is_empty());
    assert!(!repo.join("missing.lock").exists());
}

#[test]
fn config_is_paste_ready_without_a_repo_and_never_edits_files() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_jiji"))
            .current_dir(dir.path())
            .args(args)
            .output()
            .unwrap()
    };
    let jj = run(&["config"]);
    assert!(jj.status.success());
    let text = String::from_utf8(jj.stdout).unwrap();
    assert!(text.starts_with("[merge-tools.jiji]\nprogram = \"jiji\"\n"));
    assert!(text.contains("edit-args") && text.contains("merge-args"));
    let git = run(&["config", "git", "--json"]);
    assert!(git.status.success());
    let value: serde_json::Value = serde_json::from_slice(&git.stdout).unwrap();
    assert_eq!(value["target"], "git");
    let config = value["config"].as_str().unwrap();
    assert!(config.contains("[difftool \"jiji\"]") && config.contains("[mergetool \"jiji\"]"));
    assert!(!config.contains("[diff]") && !config.contains("[merge]"));
    for program in [" ", "tool\n[ui]", "\u{1b}"] {
        let error = run(&["config", "git", "--program", program]);
        assert_eq!(error.status.code(), Some(2));
        assert!(error.stdout.is_empty());
    }
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
