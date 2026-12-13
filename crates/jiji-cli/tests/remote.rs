//! Exercise the real CLI helper, transport, and reader with isolated config.
//! A stand-in for ssh records every client byte. No network or key lookup.
#![cfg(unix)]
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;

use jiji_core::remote::{Browser, Hub};
use jiji_core::review::{Action, Actor, Edit, ReviewStore};
use jiji_core::snapshot::FileDiffContent;
use jiji_core::{BackendError, RepoBackend};

#[test]
fn open_read_edit_review_and_reconnect() {
    if std::env::var_os("JIJI_SSH_TEST_CLIENT").is_some() {
        client();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let ssh = home.join("ssh");
    fs::write(
        &ssh,
        r#"#!/bin/sh
set -eu
printf '%s\n' "$@" >> "$HOME/args"
tee -a "$HOME/traffic" | "$HELPER" remote serve
"#,
    )
    .unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o700)).unwrap();
    let config = home.join("config.toml");
    fs::write(
        &config,
        "user.name='SSH Test'\nuser.email='test@example.invalid'\n",
    )
    .unwrap();
    let path =
        std::env::join_paths([home.as_path(), Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "open_read_edit_review_and_reconnect",
            "--nocapture",
        ])
        .env("PATH", path)
        .env("HOME", &home)
        .env("HELPER", env!("CARGO_BIN_EXE_jiji"))
        .env("JJ_CONFIG", config)
        .env("JIJI_SSH_TEST_CLIENT", "1")
        .env("JIJI_OFFLINE", "1")
        .env("JIJI_DATA_DIR", home.join("host-data"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .current_dir(&home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let args = fs::read_to_string(home.join("args")).unwrap();
    for required in [
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
        "-oForwardAgent=no",
        "-oForwardX11=no",
        "-oControlPath=none",
        "-oPermitLocalCommand=no",
        "-oRemoteCommand=none",
        "--",
        "test@build",
        "jiji remote serve",
    ] {
        assert!(args.lines().any(|arg| arg == required), "{required}");
    }
    assert!(!args.contains("repo with spaces"));
    let traffic = fs::read(home.join("traffic")).unwrap();
    let text = String::from_utf8_lossy(&traffic);
    assert!(text.contains("review_identity"));
    assert!(!text.contains("private note"));
    assert!(!home.join("host-data/reviews").exists());
    assert!(home.join("client-data/reviews").is_dir());
}

fn client() {
    let browser = Browser::connect("test@build").unwrap();
    let root = std::env::current_dir().unwrap();
    let folder = root.join("repo with spaces ; $quotes");
    fs::create_dir(&folder).unwrap();
    for i in 0..140 {
        fs::write(
            folder.join(format!("file-{i:03}")),
            format!("content {i}\n"),
        )
        .unwrap();
    }
    let children = browser.browse("~").unwrap().children;
    let path = children
        .iter()
        .find(|(name, _)| name.starts_with("repo with spaces"))
        .unwrap()
        .1
        .clone();
    let listing = browser.browse(&path).unwrap();
    assert!(listing.can_init && !listing.jj);
    let hub = Hub::default();
    let key = hub.attach(browser.select(&path, true).unwrap()).unwrap();
    let repo = Path::new(&key);
    let graph = hub.refresh(repo).unwrap();
    assert!(graph.repo_path.starts_with("ssh://test@build/"));
    assert!(graph.git_remotes.is_empty() && graph.resolve_tool.is_none());
    assert!(graph.workspaces.iter().all(|w| w.path.is_none()));
    assert_eq!(hub.refresh(repo).unwrap(), graph);
    let change = &graph.working_copy;
    assert!(hub.describe(repo, change, "unpublished").is_err());
    hub.published(&graph);
    let cancel = AtomicBool::new(false);
    let reader = hub
        .paged_diff(repo, &graph.operations[0].id, None, change, false)
        .unwrap()
        .unwrap();
    assert_eq!(reader.file_count(), 140);
    let first = reader.page(0..1, false, &cancel).unwrap().unwrap();
    assert!(matches!(first.files[1].content, FileDiffContent::Omitted));
    reader.index_moves(&first, &cancel).unwrap();
    assert!(reader.known_stat(139).is_some());
    let last = reader.page(139..140, false, &cancel).unwrap().unwrap();
    assert_eq!(last.files[139].path, "file-139");
    assert_eq!(reader.file(132, false).unwrap().path, "file-132");
    assert_eq!(reader.file(139, false).unwrap(), last.files[139]);
    assert_eq!(
        hub.file_version(repo, change, "file-139").unwrap().text(),
        Some("content 139\n")
    );
    assert_eq!(hub.change_detail(repo, change).unwrap().files.len(), 140);

    let doc = reader.clone().review_document(&cancel).unwrap().unwrap();
    let store = ReviewStore::new(&root.join("client-data"));
    let before = store.status(&doc).unwrap();
    let edit = Edit {
        actor: Actor::Human,
        commit_id: before.commit_id,
        version: before.version,
        action: Action::Note {
            path: "file-139".into(),
            anchor: None,
            body: "private note".into(),
        },
    };
    let after = store.edit(&hub, change, &doc, edit.clone()).unwrap();
    assert_eq!(after.notes[0].body, "private note");
    let v = after.version;
    hub.describe(repo, change, "SSH edit\n\nAn escaped \"quote\"")
        .unwrap();
    assert!(matches!(
        store.edit(&hub, change, &doc, Edit { version: v, ..edit }),
        Err(BackendError::StalePreview)
    ));
    assert!(matches!(
        hub.new_change(repo, change),
        Err(BackendError::StalePreview)
    ));
    let graph = hub.refresh(repo).unwrap();
    hub.published(&graph);
    assert!(graph
        .nodes
        .iter()
        .any(|n| n.description.contains("SSH edit")));
    fs::write(folder.join("file-139"), "External change\n").unwrap();
    assert!(matches!(
        hub.describe(repo, change, "Out of date"),
        Err(BackendError::StalePreview)
    ));
    let queued = hub.pin(&graph).unwrap();
    hub.get(&key).unwrap().disconnect();
    assert!(hub.refresh(repo).is_err());
    assert!(hub.edit_change(repo, change).is_err());
    hub.reconnect(&key).unwrap();
    assert!(hub.edit_change(repo, change).is_err());
    let refreshed = hub.refresh(repo).unwrap();
    hub.published(&refreshed);
    assert!(matches!(
        queued.new_change(repo, change),
        Err(BackendError::StalePreview)
    ));
    let queued = hub.pin(&refreshed).unwrap();
    hub.get(&key).unwrap().disconnect();
    hub.reconnect(&key).unwrap();
    hub.published(&hub.refresh(repo).unwrap());
    assert!(matches!(
        queued.new_change(repo, change),
        Err(BackendError::StalePreview)
    ));
    assert_ne!(refreshed.operations[0].id, graph.operations[0].id);
    // The old page is reconstructed from its pinned operation, even on a
    // fresh host process after a working-copy edit.
    assert_eq!(
        reader.page(139..140, false, &cancel).unwrap().unwrap(),
        last
    );
    hub.create_bookmark(repo, "remote-test", change).unwrap();
    assert!(hub
        .refresh(repo)
        .unwrap()
        .bookmarks
        .iter()
        .any(|b| b.name == "remote-test"));
    assert!(hub.resolve_conflict(repo, change, "file-139").is_err());
    hub.remove(&key);
    assert!(hub.open(repo).is_err());
}
