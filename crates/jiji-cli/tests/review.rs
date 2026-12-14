use jj_lib::{
    config::StackedConfig, ref_name::WorkspaceName, settings::UserSettings, workspace::Workspace,
};
use serde_json::Value;
use std::process::{Command, Output};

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

#[test]
fn a_parallel_review_split_leaves_only_the_other_edits_on_disk() {
    let dir = fixture();
    let root = dir.path();
    assert!(run(root, &["mark", "one file"]).status.success());
    let plan = run(root, &["split", "--parallel", "--dry-run"]);
    let json: Value = serde_json::from_slice(&plan.stdout).unwrap();
    assert_eq!(json["parallel"], true);
    assert!(root.join("with spaces/one file").exists());
    let result = run(root, &["split", "--parallel", "-m", "Separate"]);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(!root.join("with spaces/one file").exists());
    assert!(root.join("with spaces/two").exists());
}

fn mcp(dir: &tempfile::TempDir, options: &[&str], messages: &[Value]) -> Vec<Value> {
    use std::io::Write as _;
    use std::process::Stdio;
    let root = dir.path();
    let mut child = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .arg("-R")
        .arg(root.join("with spaces"))
        .args(["mcp", "--agent", "audit"])
        .args(options)
        .env("JJ_CONFIG", root.join("config.toml"))
        .env("JIJI_DATA_DIR", root.join("data"))
        .env("JIJI_OFFLINE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    writeln!(input, "{}", serde_json::json!({"jsonrpc":"2.0","id":"start","method":"initialize",
        "params":{"protocolVersion":"2025-11-25","clientInfo":{"name":"test","version":"1"},"capabilities":{}}})).unwrap();
    writeln!(
        input,
        "{}",
        serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"})
    )
    .unwrap();
    for (i, msg) in messages.iter().enumerate() {
        let mut request = msg.clone();
        request["jsonrpc"] = "2.0".into();
        request["id"] = i.into();
        writeln!(input, "{request}").unwrap();
    }
    drop(input);
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let lines: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), messages.len() + 1);
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-11-25");
    for (i, reply) in lines[1..].iter().enumerate() {
        assert_eq!(reply["id"], i);
    }
    lines.into_iter().skip(1).collect()
}

#[test]
fn overview_reviews_are_explicit_pinned_to_the_graph_and_separate_by_actor() {
    use serde_json::json;

    let dir = fixture();
    let root = dir.path();
    let read = |args: &[&str]| -> Value {
        let status = run(root, args);
        assert!(
            status.status.success(),
            "{}",
            String::from_utf8_lossy(&status.stderr)
        );
        serde_json::from_slice(&status.stdout).unwrap()
    };
    let overview = |args: &[&str]| -> Value {
        let result = Command::new(env!("CARGO_BIN_EXE_jiji"))
            .args(["--json", "-R"])
            .arg(root.join("with spaces"))
            .arg("overview")
            .args(args)
            .env("JJ_CONFIG", root.join("config.toml"))
            .env("JIJI_DATA_DIR", root.join("data"))
            .env("JIJI_OFFLINE", "1")
            .output()
            .unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        serde_json::from_slice(&result.stdout).unwrap()
    };
    let first = read(&[]);
    let start = overview(&["--reviews"]);
    let untouched = &start["lanes"][0]["changes"][0]["review"];
    assert_eq!(untouched["files"], 2);
    assert_eq!(untouched["version"], 0);
    assert_eq!(untouched["next_path"], "one file");
    assert!(!root.join("data/reviews").exists());

    read(&["mark", "one file"]);
    read(&["mark", "two", "--agent", "audit"]);
    read(&["note", "one file", "-m", "Recheck", "--hunk", "1"]);
    std::fs::write(root.join("with spaces/one file"), "new contents\n").unwrap();

    let plain = overview(&[]);
    assert!(plain["lanes"][0]["changes"][0].get("review").is_none());
    let human = overview(&["--reviews"]);
    let before = &human["lanes"][0]["changes"][0]["review"];
    assert_eq!(before["commit_id"], first["commit_id"]);
    assert_eq!(before["actor"], "human");
    assert_eq!(before["reviewed"], 1);
    assert_eq!(before["next_path"], "two");
    assert_eq!(before["open_notes"], 1);
    assert_eq!(before["stale_notes"], 0);
    let reply = mcp(
        &dir,
        &["--read-only"],
        &[json!({
            "method":"tools/call", "params":{"name":"overview","arguments":{"reviews":true}}
        })],
    );
    let agent = &reply[0]["result"]["structuredContent"]["lanes"][0]["changes"][0]["review"];
    assert_eq!(agent["actor"], "agent:audit", "{reply:?}");
    assert_eq!(agent["next_path"], "one file");
    assert_eq!(agent["reviewed"], 1);
    assert_eq!(agent["open_notes"], 1);
    let cli = overview(&["--reviews", "--agent", "audit"]);
    assert_eq!(&cli["lanes"][0]["changes"][0]["review"], agent);

    // Only an explicit snapshot incorporates the changed file.
    let next = read(&[]);
    let updated = overview(&["--reviews"]);
    let now = &updated["lanes"][0]["changes"][0]["review"];
    assert_eq!(now["commit_id"], next["commit_id"]);
    assert_eq!(now["reviewed"], 0);
    assert_eq!(now["outdated"], 1);
    assert_eq!(now["stale_notes"], 1);
    assert_eq!(now["next_path"], "one file");

    read(&["mark", "one file"]);
    read(&["split", "-m", "Separate the edits"]);
    let split = overview(&["--reviews"]);
    let changes = split["lanes"][0]["changes"].as_array().unwrap();
    assert_eq!(changes.len(), 2, "{split}");
    assert!(changes.iter().all(|n| n["review"]["files"] == 1));
    assert_ne!(
        changes[0]["review"]["commit_id"],
        changes[1]["review"]["commit_id"]
    );
}

#[test]
fn mcp_uses_the_cli_ledger_and_checks_attribution_versions_and_destinations() {
    use serde_json::json;
    let dir = fixture();
    let root = dir.path();
    let call = |name: &str, args: Value| json!({"method":"tools/call","params":{"name":name,"arguments":args}});
    let list = json!({"method":"tools/list"});
    let status = call("review_status", json!({"limit":1}));
    let responses = mcp(
        &dir,
        &["--read-only"],
        &[
            list.clone(),
            status.clone(),
            call("review_mark", json!({})),
            call("review_notes", json!({"repo":"/tmp"})),
            call("workspaces", json!({})),
            call("lanes", json!({"revset":"@"})),
        ],
    );
    assert!(responses[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["annotations"]["readOnlyHint"] == true));
    let initial = &responses[1]["result"]["structuredContent"];
    assert_eq!(initial["total"], 2);
    assert_eq!(initial["next_offset"], 1);
    assert_eq!(initial["actor"], "agent:audit");
    assert_eq!(responses[2]["error"]["code"], -32602);
    assert_eq!(responses[3]["error"]["code"], -32602);
    assert_eq!(
        responses[4]["result"]["structuredContent"]["workspaces"][0]["isCurrent"],
        true
    );
    let graph = &responses[5]["result"]["structuredContent"];
    assert!(graph["nodes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|node| node["id"] == graph["working_copy"]));
    let id = &initial["commit_id"];
    let mark = call(
        "review_mark",
        json!({"commit_id":id,"version":0,"path":"two","reviewed":true}),
    );
    let args = json!({"commit_id":id,"path":"two"});
    let dest = root.join("workspaces");
    std::fs::create_dir(&dest).unwrap();
    let answers = mcp(
        &dir,
        &["--workspace-dir", dest.to_str().unwrap()],
        &[
            call("file_diff", args),
            mark.clone(),
            mark,
            call(
                "review_note",
                json!({"commit_id":id,"version":1,"path":"two","hunk":1,"line":1,"body":"why?"}),
            ),
            call("review_notes", json!({"open":true})),
            call(
                "review_resolve",
                json!({"commit_id":id,"version":2,"id":2,"resolved":true}),
            ),
            call(
                "workspace_create",
                json!({"commit_id":id,"name":"../outside"}),
            ),
            call("workspace_create", json!({"commit_id":id,"name":"feature"})),
        ],
    );
    assert_eq!(
        answers[0]["result"]["structuredContent"]["file"]["path"],
        "two"
    );
    assert_eq!(answers[1]["result"]["structuredContent"]["version"], 1);
    assert_eq!(answers[2]["result"]["isError"], true);
    assert!(answers[2].to_string().contains("plan_stale"));
    assert_eq!(answers[3]["result"]["structuredContent"]["version"], 2);
    assert_eq!(
        answers[4]["result"]["structuredContent"]["notes"][0]["author"],
        "agent:audit"
    );
    assert_eq!(answers[5]["result"]["structuredContent"]["version"], 3);
    assert_eq!(answers[6]["result"]["isError"], true);
    assert!(!root.join("outside").exists());
    assert_eq!(answers[7]["result"]["isError"], false, "{}", answers[7]);
    assert_eq!(std::fs::read(dest.join("feature/two")).unwrap(), b"next\n");
    let report: Value = serde_json::from_slice(&run(root, &[]).stdout).unwrap();
    assert_eq!(report["notes"][0]["resolved"], true);
    assert_eq!(report["files"][1]["owners"][0], "agent:audit");
    std::fs::write(root.join("with spaces/two"), b"revised\n").unwrap();
    let stale = mcp(
        &dir,
        &[],
        &[call(
            "review_mark",
            json!({"commit_id":id,"version":3,"path":"two","reviewed":true}),
        )],
    );
    assert!(stale[0].to_string().contains("plan_stale"));
}

#[test]
fn request_import_needs_explicit_mcp_access_and_the_advertised_head() {
    use serde_json::json;
    let dir = fixture();
    let root = dir.path();
    let repo = root.join("with spaces");
    let source = root.join("project");
    std::fs::create_dir(&source).unwrap();
    let git = |path: &std::path::Path, args: &[&str]| {
        let output = Command::new("git")
            .arg("-C")
            .arg(path)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", root.join("none"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    git(&source, &["init", "-q", "-b", "main"]);
    std::fs::write(source.join("pr.txt"), "to review\n").unwrap();
    git(&source, &["add", "pr.txt"]);
    git(
        &source,
        &[
            "-c",
            "user.name=Reviewer",
            "-c",
            "user.email=r@example.net",
            "commit",
            "-qm",
            "A request",
        ],
    );
    let head = git(&source, &["rev-parse", "HEAD"]);
    git(&source, &["update-ref", "refs/pull/7/head", &head]);
    git(
        &repo,
        &["remote", "add", "origin", source.to_str().unwrap()],
    );
    let cli = Command::new(env!("CARGO_BIN_EXE_jiji"))
        .arg("-R")
        .arg(&repo)
        .args(["pr", "checkout", "7", "--dry-run", "--json"])
        .env("JJ_CONFIG", root.join("config.toml"))
        .env("JIJI_DATA_DIR", root.join("data"))
        .env("JIJI_OFFLINE", "1")
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    let info: Value = serde_json::from_slice(&cli.stdout).unwrap();
    assert_eq!(info["plan"]["head"], head);
    assert!(!root.join("with spaces-pr-7").exists());
    let call = |name: &str, args: Value| json!({"method":"tools/call","params":{"name":name,"arguments":args}});
    let preview = call("request_preview", json!({"request":"7"}));
    let attempt = |id: &str| {
        call(
            "request_checkout",
            json!({"request":"#7","name":"pr-7","head":id}),
        )
    };
    let disabled = mcp(&dir, &[], std::slice::from_ref(&preview));
    assert!(disabled[0].get("error").is_some());
    let result = mcp(
        &dir,
        &["--workspace-dir", root.to_str().unwrap(), "--requests"],
        &[preview, attempt("stale"), attempt(&head)],
    );
    assert_eq!(result[0]["result"]["structuredContent"]["head"], head);
    assert_eq!(result[1]["result"]["isError"], true);
    assert_eq!(
        result[2]["result"]["structuredContent"]["head"], head,
        "{:?}",
        result[2]
    );
    assert_eq!(
        std::fs::read_to_string(root.join("pr-7/pr.txt")).unwrap(),
        "to review\n"
    );
    assert!(!repo.join("pr.txt").exists());
}

#[test]
fn the_bundled_skill_installs_in_a_new_directory_and_preserves_edits() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let parent = root.join("agent skills");
    let bin = env!("CARGO_BIN_EXE_jiji");
    let show = Command::new(bin)
        .current_dir(root)
        .arg("skill")
        .output()
        .unwrap();
    assert!(show.status.success());
    assert_eq!(
        show.stdout,
        include_bytes!("../../../skills/jiji-review/SKILL.md")
    );
    assert!(!parent.exists());
    let install = || {
        Command::new(bin)
            .current_dir(root)
            .args(["skill", "--install-to"])
            .arg(&parent)
            .output()
            .unwrap()
    };
    let first = install();
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );
    let file = parent.join("jiji-review/SKILL.md");
    assert_eq!(std::fs::read(&file).unwrap(), show.stdout);
    assert!(parent.join("jiji-review/agents/openai.yaml").is_file());
    std::fs::write(&file, "personalized").unwrap();
    assert!(!install().status.success());
    assert_eq!(std::fs::read_to_string(file).unwrap(), "personalized");
}

#[test]
fn a_portable_review_is_private_and_feedback_is_atomic_and_guarded() {
    let dir = fixture();
    let root = dir.path();
    let repo = root.join("with spaces");
    let web = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_jiji"))
            .current_dir(root)
            .args(["--json", "-R", "with spaces", "web"])
            .args(args)
            .env("JJ_CONFIG", root.join("config.toml"))
            .env("JIJI_DATA_DIR", root.join("data"))
            .env("JIJI_OFFLINE", "1")
            .output()
            .unwrap()
    };
    let status = || serde_json::from_slice::<Value>(&run(root, &[]).stdout).unwrap();
    let text = "</script><script>fail()</script>\n";
    std::fs::write(repo.join("one file"), text).unwrap();
    assert!(run(root, &["note", "two", "-m", "Private recheck"])
        .status
        .success());
    assert!(!web(&["export", "with spaces/preview.html"])
        .status
        .success());
    assert!(!repo.join("preview.html").exists());
    let export = web(&["export", "preview.html"]);
    assert!(
        export.status.success(),
        "{}",
        String::from_utf8_lossy(&export.stderr)
    );
    assert!(!web(&["export", "preview.html"]).status.success());
    let html = std::fs::read_to_string(root.join("preview.html")).unwrap();
    assert!(html.contains("connect-src 'none'"));
    assert!(!html.contains("Private recheck"));
    assert!(!html.contains(text.trim()));
    assert!(!html.contains(root.to_str().unwrap()));
    assert!(!html.contains("<script src="));
    let (_, data) = html
        .split_once(r#"<script id="jiji-snapshot" type="application/json">"#)
        .unwrap();
    let doc: Value = serde_json::from_str(data.split_once("</script>").unwrap().0).unwrap();
    assert_eq!(
        doc["files"][0]["diff"]["content"]["hunks"][0]["lines"][0]["segments"][0]["text"],
        text.trim()
    );
    assert!(web(&["export", "copy.json", "--include-review"])
        .status
        .success());
    let copy: Value =
        serde_json::from_slice(&std::fs::read(root.join("copy.json")).unwrap()).unwrap();
    assert_eq!(copy["review"]["notes"][0]["body"], "Private recheck");
    let mut feedback = serde_json::json!({
        "format":"jiji.feedback/1","commit_id":doc["commit_id"],"change_id":doc["change_id"],
        "version":doc["version"],"actions":[
            {"action":"mark","path":"two","reviewed":true},
            {"action":"note","path":"one file","anchor":{"hunk":1,"line":["new",77]},"body":"Check escaping"}
        ]
    });
    let write = |f: &Value| {
        std::fs::write(root.join("reply.json"), serde_json::to_vec(f).unwrap()).unwrap()
    };
    write(&feedback);
    let apply = || web(&["apply", "reply.json"]);
    assert!(!apply().status.success());
    assert_eq!(status()["version"], 1);
    feedback["actions"][1]["anchor"]["line"][1] = 1.into();
    write(&feedback);
    // A misplaced download must be rejected before jj snapshots it into @.
    let inside = repo.join("jiji-feedback.json");
    std::fs::rename(root.join("reply.json"), &inside).unwrap();
    let misplaced = web(&["apply", "with spaces/jiji-feedback.json", "--dry-run"]);
    assert!(!misplaced.status.success());
    assert!(String::from_utf8_lossy(&misplaced.stderr).contains("outside"));
    std::fs::rename(inside, root.join("reply.json")).unwrap();
    assert!(web(&["apply", "reply.json", "--dry-run"]).status.success());
    assert_eq!(status()["version"], 1);
    let applied = apply();
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    let after = status();
    assert_eq!(after["version"], 3);
    assert_eq!(after["notes"][1]["author"], "agent:browser");
    assert_eq!(after["files"][1]["owners"][0], "agent:browser");
    assert!(!apply().status.success());
    feedback["version"] = 3.into();
    feedback["actions"] = serde_json::json!([
        {"action":"mark","path":"two","hunk":1,"reviewed":false},
        {"action":"mark","path":"one file","hunk":1,"reviewed":true},
        {"action":"mark","path":"two","reviewed":true},
        {"action":"mark","path":"one file","reviewed":false},
        {"action":"mark","path":"two","hunk":1,"reviewed":false}
    ]);
    write(&feedback);
    assert!(apply().status.success());
    let after = status();
    assert_eq!(after["version"], 8);
    assert!(after["files"]
        .as_array()
        .unwrap()
        .iter()
        .all(|file| file["owners"] == serde_json::json!([])));
    feedback["version"] = 8.into();
    feedback["actions"] = serde_json::json!([{"action":"resolve","id":1,"resolved":true}]);
    write(&feedback);
    assert!(!web(&["apply", "reply.json", "--human"]).status.success());
    feedback["actions"] = serde_json::json!([{"action":"mark","path":"two","reviewed":true}]);
    write(&feedback);
    std::fs::write(repo.join("two"), "overwritten\n").unwrap();
    assert!(!apply().status.success());
    assert_eq!(status()["version"], 8);
}
