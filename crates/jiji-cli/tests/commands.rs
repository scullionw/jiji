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
        "hide",
        "unhide",
        "hidden",
        "stacks",
        "status",
        "publish",
        "ready",
        "draft",
        "land",
        "watch",
        "ship",
        "take-over",
        "give-back",
        "jobs",
        "pr",
        "auth",
        "open",
        "demo",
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

#[cfg(unix)]
#[test]
fn a_background_clone_cannot_ask_for_a_password_on_the_callers_terminal() {
    use std::os::unix::fs::PermissionsExt as _;
    let dir = tempfile::tempdir().unwrap();
    let ssh = dir.path().join("ssh");
    std::fs::write(
        &ssh,
        r#"#!/bin/sh
if (exec 3</dev/tty) 2>/dev/null; then
    echo tty > "$HOME/prompt"
else
    echo "$SSH_ASKPASS_REQUIRE" > "$HOME/prompt"
fi
exit 1
"#,
    )
    .unwrap();
    std::fs::set_permissions(&ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .current_dir(dir.path())
        .env("HOME", dir.path())
        .env("JIJI_OFFLINE", "0")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("GIT_SSH_COMMAND")
        .env("GIT_SSH_VARIANT", "ssh")
        .env("GIT_SSH", ssh)
        .args(["clone", "git@example.invalid:project.git", "out"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("prompt"))
            .unwrap()
            .trim(),
        "never"
    );
    assert!(!dir.path().join("out").exists());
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
    let repo = jiji_core::canonicalize_path(dir.path()).unwrap();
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

#[test]
fn offline_walkthrough_restacks_two_real_git_branches_in_a_private_home() {
    let dir = tempfile::tempdir().unwrap();
    let here = dir.path();
    let bad = here.join("broken.toml");
    std::fs::write(&bad, "this config should never be loaded").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .current_dir(here)
        .env("JJ_CONFIG", &bad)
        .env("JIJI_DATA_DIR", here)
        .env("HOME", here)
        .env("GIT_CONFIG_GLOBAL", &bad)
        .env("GIT_DIR", here)
        .env("GIT_WORK_TREE", here)
        .env("GIT_ALLOW_PROTOCOL", "https")
        .env("TMPDIR", here)
        .env("TEMP", here)
        .env("TMP", here)
        .args(["demo", "--json"])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: jiji_cli::DemoReport = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(report.steps.len(), 6);
    use jiji_cli::DemoState::{Failing, Landed, Local, Passing};
    use jiji_core::snapshot::{ChangeDiff, DiffLineKind, FileDiffContent};
    let added = |diff: &ChangeDiff| {
        let mut text = Vec::new();
        for file in &diff.files {
            let FileDiffContent::Text {
                hunks,
                truncated: false,
                ..
            } = &file.content
            else {
                panic!("missing text for {}", file.path);
            };
            for line in hunks.iter().flat_map(|h| &h.lines) {
                if line.kind == DiffLineKind::Added {
                    text.push(
                        line.segments
                            .iter()
                            .map(|s| s.text.as_str())
                            .collect::<String>(),
                    );
                }
            }
        }
        text.join("\n")
    };
    let mixed = added(&report.original);
    assert!(mixed.contains("24 * 60") && mixed.contains("padStart"));
    let stages = [
        [Local, Local],
        [Failing, Failing],
        [Failing, Failing],
        [Passing, Passing],
        [Landed, Passing],
        [Landed, Landed],
    ];
    for (i, (step, states)) in report.steps.iter().zip(stages).enumerate() {
        for (j, change) in step.changes.iter().enumerate() {
            assert_eq!(change.state, states[j]);
            assert_eq!(change.number, (i != 0).then_some(j as u64 + 1));
            assert_eq!(change.diff.id.len(), 40);
            if change.state == Landed {
                assert_eq!(change.diff.id, report.commits[j + 1]);
            }
            let text = added(&change.diff);
            assert_eq!(text.contains("padStart"), j == 1);
            assert_eq!(text.contains("24 * 60"), j == 0);
            assert_eq!(text.contains("nextDeparture(1441)"), i >= 3 && j == 0);
        }
    }
    for i in [0, 1] {
        let id = |step: usize| &report.steps[step].changes[i].diff.id;
        assert_eq!(id(0), id(1));
        assert_eq!(id(1), id(2));
        assert_ne!(id(2), id(3));
        assert_ne!(id(3), id(4));
        assert_eq!(id(4) == id(5), i == 0);
    }
    assert!(report.steps[2].evidence[0].contains("failing"));
    assert!(report.steps[2].evidence[0].contains("nextDeparture(1440), null"));
    assert_eq!(report.checkpoints, ["blocked", "restacked", "done"]);
    assert_eq!(report.commits.len(), 3);
    for (i, sha) in report.commits.iter().enumerate() {
        assert!(sha.len() == 40 && sha.bytes().all(|c| c.is_ascii_hexdigit()));
        assert!(!report.commits[..i].contains(sha));
        assert!(report.steps[5].evidence[0].contains(&sha[..10]));
    }
    let count = |name: &str| {
        report
            .operations
            .iter()
            .filter(|op| op.starts_with(name))
            .count()
    };
    assert_eq!(count("split commit"), 1);
    assert_eq!(count("Created 2 bookmarks"), 1);
    assert_eq!(count("push bookmarks "), 2);
    assert_eq!(count("rebase commit"), 2);
    assert_eq!(count("fetch from git remote"), 2);
    assert_eq!(count("delete bookmark"), 2);
    assert_eq!(
        std::fs::read_to_string(&bad).unwrap(),
        "this config should never be loaded"
    );
    assert_eq!(std::fs::read_dir(here).unwrap().count(), 1);
}
