//! Generate a disposable repository and time the same reader used in the
//! workbench. Run with scripts/bench-review.py, which isolates all user config.
#[path = "review_bench/fixtures.rs"]
mod fixtures;

use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use base64::Engine as _;
use jiji_core::jj::DiffStat;
use jiji_core::snapshot::{FileDiffContent, FileStatus, NewMergeRequest};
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
    let fresh = args.get(4).map_or(Ok(1), |s| s.parse::<usize>())?;
    assert!(runs > 0 && fresh > 0);
    let case = args[2].as_str();
    let jump = args.iter().skip(5).any(|s| s == "--jump");
    let packed = args.iter().skip(5).any(|s| s == "--packed");
    let expanded_file = matches!(case, "large" | "repeated");
    let (files, lines, edits) = match case {
        "tiny" | "history" => (1, 120, 4),
        "real" => (37, 0, 0),
        "minified" | "repeated" | "unicode" => (1, 1, 1),
        "wide" => (500, 500, 1),
        "dense" => (500, 150, 7),
        "beyond" => (1200, 30, 1),
        "single" => (1, 6000, 300),
        "large" => (1, 40000, 1),
        "rename" => (200, 100, 1),
        "stack" => (1, 120, 1),
        "media" => (3, 150, 7),
        "conflict" => (1, 12, 0),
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
    // A commit can start a detached repack in the middle of setup, leaving
    // the base packed and the working copy loose on high-file-count cases.
    // Configure only the disposable repository we just created.
    git(&["config", "maintenance.auto", "false"]);
    git(&["config", "gc.auto", "0"]);
    let text_files = if case == "media" { 1 } else { files };
    if case == "history" {
        fixtures::history(root)?;
    }
    match case {
        "real" => fixtures::historical(root, false)?,
        "minified" => fixtures::minified(root, false)?,
        "repeated" | "unicode" => fs::write(root.join("bundle.txt"), "old\n")?,
        _ => {
            for i in 0..text_files {
                edit(root, i, lines, 0, false);
            }
        }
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
    let initial = setup.refresh(root)?;
    if case == "media" {
        // Same valid 16 × 16 PNG as the desktop decoder's clear.png.
        let png = base64::engine::general_purpose::STANDARD.decode(
            "iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAYAAAAf8/9hAAAALElEQVR42mMQ6en5TwA/BuLjQLwaiPuBuBiIw4HYGojlGUYNGDVg1IDhYgAAstXsELegBFoAAAAASUVORK5CYII="
        )?;
        fs::write(root.join("icon.png"), png)?;
        fs::write(root.join("opaque.bin"), vec![0; 512 * 1024])?;
    }
    if case == "conflict" {
        let base = &initial
            .nodes
            .iter()
            .find(|n| n.id == initial.working_copy)
            .unwrap()
            .parents[0];
        let file = root.join("src/m0000/file_00000.rs");
        fs::write(&file, "pub const VALUE: u32 = 1;\n")?;
        let left = setup.refresh(root)?.working_copy;
        setup.new_change(root, base)?;
        fs::write(&file, "pub const VALUE: u32 = 2;\n")?;
        let right = setup.refresh(root)?.working_copy;
        setup.new_merge_change(
            root,
            &NewMergeRequest {
                parents: &[left, right],
                description: "Compare conflicting values",
                move_bookmarks: &[],
            },
        )?;
    }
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
    match case {
        "real" => fixtures::historical(root, true)?,
        "minified" => fixtures::minified(root, true)?,
        "unicode" => {
            let mut text = "abcdefghi中👩‍💻".repeat(13_000);
            text.push_str(" VALUE\n");
            fs::write(root.join("bundle.txt"), text)?;
        }
        "repeated" => {
            let mut text = "a".repeat(4 * 1024 * 1024 + 37);
            text.push('\n');
            fs::write(root.join("bundle.txt"), text)?;
        }
        _ if edits > 0 => {
            for i in 0..text_files {
                edit(root, i, lines, edits, case == "rename");
            }
        }
        _ => {}
    }
    let snap = setup.refresh(root)?;
    drop(setup);
    let prepare_storage = || -> std::io::Result<()> {
        if packed {
            git(&["repack", "-a", "-d", "-q"]);
        }
        let count = Command::new("git")
            .args(["count-objects", "-v"])
            .env("LC_ALL", "C")
            .current_dir(root)
            .output()?;
        assert!(count.status.success());
        let storage = String::from_utf8_lossy(&count.stdout);
        let objects = |prefix: &str| {
            storage
                .lines()
                .find_map(|line| line.strip_prefix(prefix))
                .and_then(|value| value.parse::<u64>().ok())
                .unwrap_or_else(|| panic!("Missing {prefix} in {storage}"))
        };
        assert_eq!(objects("count: ") > 0, !packed, "{storage}");
        assert_eq!(objects("in-pack: ") > 0, packed, "{storage}");
        Ok(())
    };
    prepare_storage()?;
    let mut backend = JjBackend::default();
    let mut expected = vec![snap.working_copy.clone()];
    // The stack has a known, linear ancestry. Navigation must actually
    // land on these revisions, including the last key in each burst.
    if case == "stack" {
        for _ in 0..17 {
            let last = expected.last().unwrap();
            let node = snap.nodes.iter().find(|node| &node.id == last).unwrap();
            expected.push(node.parents[0].clone());
        }
    }
    let op = &snap.operations[0].id;
    let id = &snap.working_copy;
    let stop = AtomicBool::new(false);
    let mut samples = Vec::new();
    let mut totals = None;
    for iteration in 0..runs + fresh {
        if iteration > 0 && iteration < fresh {
            backend = JjBackend::default();
        }
        let start = Instant::now();
        std::hint::black_box(backend.open(root)?);
        let recorded = micros(start);
        let start = Instant::now();
        std::hint::black_box(backend.refresh(root)?);
        let refresh = micros(start);
        if case == "clean" {
            samples.push(json!({"recorded":recorded,"refresh":refresh}));
            continue;
        }
        let start = Instant::now();
        let draft = backend.diff_session(root, op, None, id, false)?.unwrap();
        let provisional = draft.renames_pending();
        let end = draft.preview_end();
        let preview = draft.page(0..end, false, &stop)?.unwrap();
        let list = micros(start);
        let reader = draft.resolve_renames()?;
        assert_eq!(reader.file_count(), files);
        let explicit;
        let first = if provisional || expanded_file {
            explicit = reader.file(0, expanded_file)?;
            &explicit
        } else {
            &preview.files[0]
        };
        let first_us = micros(start);
        if provisional && end > 0 {
            assert_eq!(
                first, &preview.files[0],
                "provisional content changed after pairing"
            );
        }
        match case {
            "media" => {
                assert!(
                    matches!(&first.content,FileDiffContent::Image {new:Some(image),..} if image.data.is_some())
                );
                assert!(matches!(
                    preview.files[1].content,
                    FileDiffContent::Binary {
                        new_size: Some(524288),
                        ..
                    }
                ));
            }
            "conflict" => assert!(
                matches!(&first.content,FileDiffContent::Conflict {sections,..} if !sections.is_empty())
            ),
            _ => assert!(matches!(
                first.content,
                FileDiffContent::Text {
                    truncated: false,
                    ..
                }
            )),
        }
        if case == "rename" {
            for file in reader.detail().files {
                assert_eq!(file.status, FileStatus::Renamed);
                assert_eq!(
                    file.path.replacen("new/", "src/", 1),
                    file.renamed_from.unwrap()
                );
            }
        }
        let start = Instant::now();
        let last = reader.file(files - 1, expanded_file)?;
        let jump = micros(start);
        if case == "conflict" {
            assert_eq!(&last, first);
        } else {
            assert!(matches!(
                last.content,
                FileDiffContent::Text {
                    truncated: false,
                    ..
                }
            ));
        }
        let start = Instant::now();
        let stats = reader.stats(&stop)?.unwrap();
        let counts = micros(start);
        assert_eq!(stats.len(), files);
        let mut observed = (0, 0);
        for (i, stat) in stats.into_iter().enumerate() {
            if let DiffStat::Text { added, removed } = &stat {
                observed.0 += added;
                observed.1 += removed;
                if case == "real" {
                    assert!(added + removed > 0);
                    continue;
                }
            }
            let want = match case {
                "media" if i < 2 => DiffStat::Binary,
                "conflict" => DiffStat::Unavailable,
                _ => DiffStat::Text {
                    added: edits as u32,
                    removed: edits as u32,
                },
            };
            assert_eq!(stat, want, "{case} totals mismatch in file {i}");
        }
        if case == "real" {
            // jj diff --stat and the complete pre-paging implementation.
            // Git chooses different matches between repeated lines.
            assert_eq!(observed, (3334, 1377));
        }
        if case != "conflict" {
            totals = Some(observed);
        }
        let start = Instant::now();
        reader.index_moves(&preview, &stop)?;
        let moves = micros(start);
        assert!(reader.moves().is_some());
        let mut row = json!({"recorded":recorded,"refresh":refresh,"list":list,"first":first_us,"last":jump,"remaining_stats":counts,"moves_after_stats":moves});
        if expanded_file {
            // The desktop's ordinary preview initially contains the size
            // warning. Count that version before the user asks to expand.
            // Separate this from a fresh, immediate expansion above.
            let background = backend.diff_session(root, op, None, id, false)?.unwrap();
            let start = Instant::now();
            background.index_moves(&preview, &stop)?;
            row["background_count"] = json!(micros(start));
            assert_eq!(
                background.known_stat(0),
                Some(DiffStat::Text {
                    added: 1,
                    removed: 1
                })
            );
            let start = Instant::now();
            let expanded = background.file(0, true)?;
            row["after_count"] = json!(micros(start));
            assert_eq!(&expanded, first);
        }
        if case == "history" {
            let start = Instant::now();
            let page = backend.graph_snapshot(root, None, 0, false)?;
            row["graph"] = json!(micros(start));
            assert!(page.truncated && page.nodes.len() >= 1000);
            let start = Instant::now();
            let full = backend.graph_snapshot(root, None, 1000, false)?;
            row["more_history"] = json!(micros(start));
            assert!(!full.truncated && full.nodes.len() >= 1501);
        }
        samples.push(row);
    }
    let warm = samples.split_off(fresh);
    if jump {
        // Put the measured change two steps from @, beyond the neighbor
        // prefetch. Both descendants have real content to paint.
        let mut tip = id.clone();
        for i in 1..=2 {
            backend.new_change(root, &tip)?;
            fs::write(root.join("next.txt"), format!("Step {i}\n"))?;
            tip = backend.refresh(root)?.working_copy;
        }
        expected.push(tip);
        // The desktop opens this repository after both descendants exist.
        prepare_storage()?;
    }
    println!(
        "{}",
        json!({"files":files,"added":totals.map(|t| t.0),"removed":totals.map(|t| t.1),"targets":expected,
            "cold":samples[0],"fresh":samples,"warm":warm})
    );
    Ok(())
}
