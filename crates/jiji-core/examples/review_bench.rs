//! Generate a disposable repository and time the same reader used in the
//! workbench. Run with scripts/bench-review.py, which isolates all user config.
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use jiji_core::jj::DiffStat;
use jiji_core::snapshot::FileDiffContent;
use jiji_core::{JjBackend, RepoBackend};
use serde_json::json;

fn micros(start: Instant) -> u64 {
    start.elapsed().as_micros() as u64
}

fn edit(root: &Path, index: usize, lines: usize, edits: usize, rename: bool) {
    let file = format!("m{:04}/file_{index:05}.rs", index / 50);
    let path = root.join(if rename { "new" } else { "src" }).join(&file);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut text = String::with_capacity(lines * 44);
    for n in 0..lines {
        let changed = edits > 0 && {
            let k = n * edits / lines;
            n == lines * (2 * k + 1) / (2 * edits)
        };
        let value = if changed { n + 100_000 } else { n };
        writeln!(
            text,
            "pub const F{index:05}_VALUE_{n:05}: u32 = {value:06};"
        )
        .unwrap();
    }
    fs::write(path, text).unwrap();
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args: Vec<_> = std::env::args().collect();
    let root = Path::new(&args[1]);
    let runs: usize = args[3].parse()?;
    assert!(runs > 0);
    let case = args[2].as_str();
    let (files, lines, edits) = match case {
        "tiny" => (1, 120, 4),
        "wide" => (500, 500, 1),
        "dense" => (500, 150, 7),
        "beyond" => (1200, 30, 1),
        "single" => (1, 6000, 300),
        "large" => (1, 40000, 1),
        "rename" => (200, 100, 1),
        "stack" => (1, 120, 1),
        "clean" => (30000, 2, 0),
        _ => panic!("unknown fixture"),
    };
    // Refuse an existing destination, even if it looks like a fixture.
    fs::create_dir(root)?;
    let git = |args: &[&str]| {
        assert!(Command::new("git")
            .args(args)
            .current_dir(root)
            .status()
            .unwrap()
            .success())
    };
    git(&["init", "-q", "-b", "main"]);
    for i in 0..files {
        edit(root, i, lines, 0, false);
    }
    git(&["add", "-A"]);
    git(&[
        "-c",
        "user.name=Benchmark",
        "-c",
        "user.email=bench@example.invalid",
        "commit",
        "-qm",
        "Initial",
    ]);
    let setup = JjBackend::default();
    setup.init_colocated(root)?;
    setup.refresh(root)?;
    if case == "stack" {
        for n in 0..22 {
            fs::write(root.join("history.txt"), format!("version {n}\n"))?;
            let snap = setup.refresh(root)?;
            setup.new_change(root, &snap.working_copy)?;
        }
    }
    if case == "rename" {
        fs::rename(root.join("src"), root.join("new"))?;
    }
    if edits > 0 {
        for i in 0..files {
            edit(root, i, lines, edits, case == "rename");
        }
    }
    let snap = setup.refresh(root)?;
    drop(setup);
    let backend = JjBackend::default();
    let op = &snap.operations[0].id;
    let id = &snap.working_copy;
    let stop = AtomicBool::new(false);
    let mut samples = Vec::new();
    for _ in 0..=runs {
        let start = Instant::now();
        std::hint::black_box(backend.open(root)?);
        let recorded = micros(start);
        let start = Instant::now();
        std::hint::black_box(backend.refresh(root)?);
        let refresh = micros(start);
        if edits == 0 {
            samples.push(json!({"recorded":recorded,"refresh":refresh}));
            continue;
        }
        let start = Instant::now();
        let draft = backend.diff_session(root, op, None, id, false)?.unwrap();
        let provisional = draft.renames_pending();
        let end = if provisional {
            0
        } else if files <= 8 {
            files
        } else {
            1
        };
        let preview = draft.page(0..end, false, &stop)?.unwrap();
        let list = micros(start);
        let reader = draft.resolve_renames()?;
        assert_eq!(reader.file_count(), files);
        let first = if provisional || case == "large" {
            reader.file(0, case == "large")?
        } else {
            preview.files.into_iter().next().unwrap()
        };
        let first_us = micros(start);
        assert!(matches!(
            first.content,
            FileDiffContent::Text {
                truncated: false,
                ..
            }
        ));
        let start = Instant::now();
        let last = reader.file(files - 1, case == "large")?;
        let jump = micros(start);
        assert!(matches!(
            last.content,
            FileDiffContent::Text {
                truncated: false,
                ..
            }
        ));
        let start = Instant::now();
        let stats = reader.stats(&stop)?.unwrap();
        let counts = micros(start);
        let expected = DiffStat::Text {
            added: edits as u32,
            removed: edits as u32,
        };
        assert!(
            stats.iter().all(|s| *s == expected),
            "{case} totals mismatch"
        );
        samples.push(json!({"recorded":recorded,"refresh":refresh,"list":list,"first":first_us,"last":jump,"remaining_stats":counts}));
    }
    println!(
        "{}",
        json!({"files":files,"added":files*edits,"removed":files*edits,"cold":samples.remove(0),"warm":samples})
    );
    Ok(())
}
