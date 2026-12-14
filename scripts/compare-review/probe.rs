//! A paired, local measurement on the disposable fixtures from review_bench.
//! The comparably scoped measurement is "stats". The other path reports
//! intermediate stages because different work is done on each side.
use jayjay_core::Repo;
use jiji_core::{JjBackend, RepoBackend, jj::DiffStat, snapshot::FileDiffContent};
use serde_json::{Value, json};
use std::{env, hint::black_box, path::Path, sync::atomic::AtomicBool, time::Instant};

fn main() {
    let args: Vec<_> = env::args().collect();
    let path = Path::new(&args[1]);
    assert!(path.join(".jj").is_dir() && path.parent().unwrap().join("bench-fixtures").is_file());
    let case = path.file_name().unwrap().to_str().unwrap();
    let runs: usize = args[2].parse().unwrap();
    let seed: usize = args[3].parse().unwrap();
    let snap = JjBackend::default().open(path).unwrap();
    let rev = &snap.working_copy;
    let op = &snap.operations[0].id;
    let stop = AtomicBool::new(false);

    // Fresh includes handle construction. Reuse gets its own priming run
    // before measurement. Neither mode flushes the OS file cache.
    for (series, (do_stats, fresh)) in [(true, true), (true, false), (false, true), (false, false)]
        .into_iter()
        .enumerate()
    {
        let mut a = None;
        let mut b = None;
        let mut output: Vec<Value> = vec![];
        for iteration in 0..=runs {
            let jiji_first = (iteration + seed + series) % 2 == 0;
            let mut pair = json!({
                "i": iteration,
                "first": if jiji_first { "jiji" } else { "jayjay" }
            });
            for jiji in [jiji_first, !jiji_first] {
                if fresh {
                    a = None;
                    b = None;
                }
                let then = Instant::now();
                let ns = || then.elapsed().as_nanos() as u64;
                if jiji {
                    let repo = a.get_or_insert_with(JjBackend::default);
                    let draft = repo
                        .diff_session(path, op, None, rev, false)
                        .unwrap()
                        .unwrap();
                    if do_stats {
                        let reader = draft.resolve_renames().unwrap();
                        let stats = reader.stats(&stop).unwrap().unwrap();
                        let (mut plus, mut minus) = (0u32, 0u32);
                        for item in &stats {
                            let DiffStat::Text { added, removed } = *item else {
                                panic!("non-text change")
                            };
                            plus += added;
                            minus += removed;
                        }
                        let totals = black_box([stats.len() as u32, plus, minus]);
                        let time = ns();
                        pair["jiji"] = json!({"ns": time, "totals": totals});
                    } else {
                        let listing = ns();
                        let preview = draft
                            .page(0..draft.preview_end(), false, &stop)
                            .unwrap()
                            .unwrap();
                        let reader = draft.resolve_renames().unwrap();
                        let expanded = case == "large";
                        let explicit;
                        let first = if draft.renames_pending() || expanded {
                            explicit = reader.file(0, expanded).unwrap();
                            &explicit
                        } else {
                            &preview.files[0]
                        };
                        let time = ns();
                        let FileDiffContent::Text {
                            hunks,
                            truncated: false,
                            ..
                        } = &black_box(first).content
                        else {
                            panic!("no complete text")
                        };
                        assert!(!hunks.is_empty());
                        pair["jiji"] = json!({
                            "ns": time, "list_ns": listing,
                            "path": first.path, "old": first.renamed_from,
                            "files": reader.file_count(), "commit": reader.commit_id()
                        });
                    }
                } else {
                    let repo = b.get_or_insert_with(|| Repo::open(path).unwrap());
                    if do_stats {
                        let stats = repo.diff_stats(rev).unwrap();
                        let totals =
                            black_box([stats.files_changed, stats.insertions, stats.deletions]);
                        let time = ns();
                        pair["jayjay"] = json!({"ns": time, "totals": totals});
                    } else {
                        let draft = repo.show_summary_deferring_renames(rev).unwrap();
                        let listing = ns();
                        let resolved;
                        let detail = if draft.renames_pending {
                            resolved = repo.show_summary(rev).unwrap();
                            &resolved
                        } else {
                            &draft
                        };
                        let first = detail.diff.first().unwrap();
                        let file = if let Some(old) = &first.old_path {
                            repo.show_file_rename(rev, old, &first.path).unwrap()
                        } else {
                            repo.show_file(rev, &first.path).unwrap()
                        };
                        let old = file.old.content.as_deref().unwrap_or_default();
                        let new = file.new.content.as_deref().unwrap_or_default();
                        let loaded = ns();
                        let mut result = jj_diff::compute_file_diff(&first.path, old, new, false);
                        result.detect_moves(old, new);
                        let time = ns();
                        assert!(black_box(&result).lines.iter().any(|l| matches!(
                            l.style,
                            jj_diff::DiffSpanStyle::Added | jj_diff::DiffSpanStyle::Removed
                        )));
                        pair["jayjay"] = json!({
                            "ns": time, "list_ns": listing, "blob_ns": loaded,
                            "path": first.path, "old": first.old_path,
                            "files": detail.diff.len(), "commit": detail.info.commit_id.id
                        });
                    }
                }
            }
            if !do_stats {
                for name in ["files", "path", "old", "commit"] {
                    assert_eq!(pair["jiji"][name], pair["jayjay"][name], "{case} {pair}");
                }
                if case == "rename" {
                    assert!(pair["jiji"]["old"].is_string());
                }
            }
            if iteration != 0 {
                output.push(pair);
            }
        }
        println!(
            "{}",
            json!({
                "case": case,
                "operation": if do_stats { "stats" } else { "preview" },
                "handle": if fresh { "fresh" } else { "retained" },
                "pairs": output
            })
        );
    }
}
