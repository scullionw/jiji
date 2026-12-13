//! Inspect a path across the local history, including beyond the graph lens.
use std::fmt::Write as _;

use jiji_core::snapshot::{DiffLineKind, FileDiffContent};
use jiji_core::RepoBackend;

use crate::output::{clean, Output};
use crate::{LocalVcs, Result};

#[derive(Debug, clap::Subcommand)]
pub enum File {
    /// List commits touching the path, following recorded copies and renames
    History {
        path: String,
        #[arg(short = 'r', long, default_value = "@")]
        revision: String,
        #[arg(long,default_value_t=100,value_parser=clap::value_parser!(u32).range(1..=10_000))]
        limit: u32,
    },
    /// Compare the file between two revisions, optionally across a rename
    Compare {
        path: String,
        #[arg(long)]
        from: String,
        #[arg(long)]
        from_path: Option<String>,
        #[arg(short = 'r', long, default_value = "@")]
        revision: String,
    },
}

pub(super) fn execute(vcs: &LocalVcs, file: File, out: &mut Output) -> Result<i32> {
    let root = &vcs.path;
    let mut text = String::new();
    vcs.backend.refresh(root)?;
    match file {
        File::History {
            path,
            revision,
            limit,
        } => {
            let history = vcs
                .backend
                .file_history(root, &revision, &path, limit as usize)?;
            for item in &history.revisions {
                let _ = writeln!(
                    text,
                    "{}  {}  {}  {}  {}",
                    item.change_id,
                    &item.key.commit_id[..12],
                    clean(&item.key.path),
                    clean(&item.author),
                    clean(&item.title)
                );
            }
            if history.truncated {
                text.push_str("Older changes omitted. Increase --limit to see more.\n");
            }
            out.emit(&history, text)?;
        }
        File::Compare {
            path,
            from,
            from_path,
            revision,
        } => {
            let a = vcs
                .backend
                .file_version(root, &from, from_path.as_deref().unwrap_or(&path))?;
            let b = vcs.backend.file_version(root, &revision, &path)?;
            let diff = jiji_core::inspect::compare_files(&a, &b)?;
            if diff.files.is_empty() {
                text.push_str("No differences.\n");
            }
            for f in &diff.files {
                let _ = writeln!(
                    text,
                    "--- {} {}\n+++ {} {}",
                    clean(&a.key.path),
                    a.key.commit_id,
                    clean(&b.key.path),
                    b.key.commit_id
                );
                if a.executable != b.executable {
                    let _ = writeln!(text, "executable {} → {}", a.executable, b.executable);
                }
                match &f.content {
                    FileDiffContent::Text {
                        hunks, truncated, ..
                    } => {
                        for hunk in hunks {
                            let _ = writeln!(text, "@@ -{} +{} @@", hunk.old_start, hunk.new_start);
                            for line in &hunk.lines {
                                text.push(match line.kind {
                                    DiffLineKind::Added => '+',
                                    DiffLineKind::Removed => '-',
                                    _ => ' ',
                                });
                                for segment in &line.segments {
                                    text.push_str(&clean(&segment.text));
                                }
                                text.push('\n');
                            }
                        }
                        if *truncated {
                            text.push_str("Comparison truncated.\n");
                        }
                    }
                    _ => text.push_str("Binary or oversized content.\n"),
                }
            }
            out.emit(&diff, text)?;
        }
    }
    Ok(0)
}
