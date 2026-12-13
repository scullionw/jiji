use super::*;
use std::{
    fs,
    sync::atomic::{AtomicBool, Ordering},
};

fn fixture() -> (tempfile::TempDir, JjBackend) {
    let dir = tempfile::tempdir().unwrap();
    pollster::block_on(Workspace::init_simple(
        &test_settings(),
        dir.path(),
        DEFAULT,
    ))
    .unwrap();
    (dir, test_backend())
}

const TOOLS: &str = r#"
[fix.tools.z-upper]
command = ["tr", "[:lower:]", "[:upper:]"]
patterns = ["glob:'**/*.txt'", "glob:'*.txt'"]
[fix.tools.a-trim]
command = ["sed", "s/untidy/neat/g"]
patterns = ["all()"]
[fix.tools.skip]
command = ["false"]
patterns = ["all()"]
enabled = false
[fix.tools.broken]
command = ["sh", "-c", "echo 'broken tool' >&2; echo damaged; exit 3"]
patterns = ["bad.txt"]
"#;

#[test]
fn tools_chain_deduplicate_skip_failures_propagate_and_undo_together() {
    let (dir, b) = fixture();
    let p = dir.path();
    write_repo_config(p, TOOLS);
    fs::write(p.join("ok.txt"), "untidy\n").unwrap();
    fs::write(p.join("bad.txt"), "untidy\n").unwrap();
    fs::write(p.join("untouched.rs"), "lower\n").unwrap();
    let root = b.open(p).unwrap().working_copy;
    b.new_change(p, &root).unwrap();
    fs::write(p.join("ok.txt"), "untidy child\n").unwrap();
    let child = b.refresh(p).unwrap().working_copy;
    let plan = b.preview_formatters(p, &[child, root.clone()]).unwrap();
    assert_eq!(plan.affected, 2);
    assert_eq!(plan.tools.len(), 3);
    let result = b.run_formatters(p, &plan, &AtomicBool::new(false)).unwrap();
    assert_eq!(
        (
            result.changed_versions,
            result.fixed_commits,
            result.failed_versions
        ),
        (2, 2, 1)
    );
    assert_eq!(result.failures[0].path, "bad.txt");
    assert!(result.failures[0].reason.contains("broken tool"));
    assert_eq!(
        fs::read_to_string(p.join("ok.txt")).unwrap(),
        "NEAT CHILD\n"
    );
    assert_eq!(fs::read_to_string(p.join("bad.txt")).unwrap(), "untidy\n");
    assert_eq!(
        fs::read_to_string(p.join("untouched.rs")).unwrap(),
        "lower\n"
    );
    let plan = b.preview_formatters(p, &[root]).unwrap();
    let again = b.run_formatters(p, &plan, &AtomicBool::new(false)).unwrap();
    assert!(again.outcome.operation_id.is_none());
    assert_eq!(
        plan.operation,
        b.preview_formatters(p, &plan.commits).unwrap().operation
    );
    b.undo(p).unwrap();
    assert_eq!(
        fs::read_to_string(p.join("ok.txt")).unwrap(),
        "untidy child\n"
    );
}

#[test]
fn line_ranges_are_per_file_and_deletion_only_changes_obey_the_zero_range_option() {
    let (dir, b) = fixture();
    let p = dir.path();
    let file = p.join("a $root.txt");
    let gone = p.join("gone.txt");
    fs::write(&file, "old\nb\nc\nd\nold\n").unwrap();
    fs::write(&gone, "a\nb\n").unwrap();
    let parent = b.open(p).unwrap().working_copy;
    b.new_change(p, &parent).unwrap();
    fs::write(&file, "new\nb\nc\nd\nnew\n").unwrap();
    fs::write(&gone, "a\n").unwrap();
    let rev = b.refresh(p).unwrap().working_copy;
    let command = r#"[fix.tools.ranges]
command=["sh","-c","printf '%s\\n' \"$@\"; cat", "script", "$path"]
patterns=["all()"]
"#;
    let run = |ranges: &str| {
        write_repo_config(p, &format!("{command}\n{ranges}"));
        let plan = b.preview_formatters(p, std::slice::from_ref(&rev)).unwrap();
        b.run_formatters(p, &plan, &AtomicBool::new(false)).unwrap();
    };
    run("line-range-args = [\"--range\", \"$first:$last\"]");
    assert!(fs::read_to_string(&file)
        .unwrap()
        .starts_with("a $root.txt\n--range\n1:1\n--range\n5:5\nnew\n"));
    assert_eq!(fs::read_to_string(&gone).unwrap(), "a\n");
    b.undo(p).unwrap();
    run("line-range-arg = \"--range=$first:$last\"\nrun-tool-if-zero-line-ranges=true");
    assert!(fs::read_to_string(&file)
        .unwrap()
        .starts_with("a $root.txt\n--range=1:1\n--range=5:5\nnew\n"));
    assert_eq!(fs::read_to_string(&gone).unwrap(), "gone.txt\na\n");
}

#[test]
fn no_formatters_run_for_immutable_unconfigured_forged_or_stale_plans() {
    let (dir, b) = fixture();
    let p = dir.path();
    fs::write(p.join("test"), "start").unwrap();
    let rev = b.open(p).unwrap().working_copy;
    let preview = || b.preview_formatters(p, std::slice::from_ref(&rev));
    assert!(preview().is_err());
    let cfg = r#"[fix.tools.test]
command=["sh","-c","touch ran; cat"]
patterns=["all()"]
"#;
    write_repo_config(p, &format!("{cfg}\nrun-tool-if-zero-line-ranges=true"));
    assert!(preview().is_err());
    write_repo_config(
        p,
        &format!("{cfg}\n[revset-aliases]\n'immutable_heads()'='@'"),
    );
    assert!(matches!(preview(), Err(BackendError::ImmutableChange(_))));
    write_repo_config(p, cfg);
    let mut plan = preview().unwrap();
    let run = |plan: &crate::formatting::Plan| b.run_formatters(p, plan, &AtomicBool::new(false));
    plan.affected += 1;
    assert!(matches!(run(&plan), Err(BackendError::StalePreview)));
    let plan = preview().unwrap();
    write_repo_config(p, &cfg.replace("cat", "echo new"));
    assert!(matches!(run(&plan), Err(BackendError::StalePreview)));
    write_repo_config(p, cfg);
    fs::write(p.join("test"), "new").unwrap();
    assert!(matches!(run(&plan), Err(BackendError::StalePreview)));
    assert!(!p.join("ran").exists());
}

#[test]
fn outside_edits_and_cancellation_discard_the_pending_rewrite() {
    let (dir, b) = fixture();
    let p = dir.path();
    fs::write(p.join("test"), "initial").unwrap();
    let id = b.open(p).unwrap().working_copy;
    for cancel in [true, false] {
        let cmd = if cancel {
            "echo ready > .jj/signal; sleep 40"
        } else {
            "echo outside > test; echo override"
        };
        write_repo_config(
            p,
            &format!("[fix.tools.test]\ncommand=['sh','-c','{cmd}']\npatterns=['test']\n"),
        );
        b.refresh(p).unwrap();
        let plan = b.preview_formatters(p, std::slice::from_ref(&id)).unwrap();
        let flag = AtomicBool::new(false);
        let result = std::thread::scope(|scope| {
            if cancel {
                scope.spawn(|| {
                    for _ in 0..200 {
                        if p.join(".jj/signal").exists() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                    flag.store(true, Ordering::Release);
                });
            }
            b.run_formatters(p, &plan, &flag)
        });
        if cancel {
            let error = result.unwrap_err();
            assert!(error.to_string().contains("Cancelled"), "{error:?}");
            assert_eq!(fs::read_to_string(p.join("test")).unwrap(), "initial");
        } else {
            assert!(matches!(result, Err(BackendError::StalePreview)));
            assert_eq!(fs::read_to_string(p.join("test")).unwrap(), "outside\n");
        }
    }
}
