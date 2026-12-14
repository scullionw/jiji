//! Local-only review commands. A CLI and desktop on the same machine
//! share the same locked ledger, revision guards and split coordinates.
use crate::output::{clean, Output};
use crate::{Error, LocalVcs, Result};
use clap::{Subcommand, ValueEnum};
use jiji_core::review::{
    Action, Actor, Anchor, Document, Edit, NoteState, ReviewStore, Side, Status,
};
use jiji_core::RepoBackend;
use std::fmt::Write as _;
use std::sync::atomic::AtomicBool;

#[derive(Debug, clap::Args)]
pub struct Args {
    /// Exactly one visible jj revision
    #[arg(short = 'r', long, global = true, default_value = "@")]
    revision: String,
    /// Keep automated decisions separate from human reviews
    #[arg(long, global = true)]
    agent: Option<String>,
    /// Require the full commit ID returned by status
    #[arg(long, global = true)]
    commit: Option<String>,
    /// Require this local review version before making a change
    #[arg(long, global = true)]
    if_version: Option<u64>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, clap::Args)]
struct Mark {
    /// Exact repository-relative path
    path: String,
    /// One-based hunk number. Omit to cover the entire file
    #[arg(long)]
    hunk: Option<usize>,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum Which {
    Old,
    New,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Show the review, changed groups and all local notes
    Status {
        #[arg(long)]
        unreviewed: bool,
    },
    /// Mark a file or hunk reviewed
    Mark(Mark),
    /// Undo a review decision for a file or hunk
    Unmark(Mark),
    /// Leave an anchored note on a path, hunk or source line
    Note {
        #[command(flatten)]
        at: Mark,
        #[arg(short = 'm', long)]
        message: String,
        #[arg(long, requires = "hunk")]
        line: Option<u32>,
        #[arg(long, requires = "line")]
        side: Option<Which>,
    },
    /// List local notes, including stale anchors and missing paths
    Notes {
        #[arg(long)]
        open: bool,
        #[arg(long)]
        stale: bool,
    },
    /// Resolve a local note by its ID
    Resolve { id: u64 },
    /// Reopen a resolved note by its ID
    Reopen { id: u64 },
    /// Find the next unreviewed file, wrapping at the end
    Next {
        #[arg(long)]
        after: Option<String>,
    },
    /// Split reviewed edits into a separate change
    Split {
        /// Create siblings on the original parents instead of a stack
        #[arg(short, long)]
        parallel: bool,
        /// Carve out the unreviewed edits instead
        #[arg(long)]
        unreviewed: bool,
        /// Show the exact file and hunk selection without splitting
        #[arg(long)]
        dry_run: bool,
        /// Description of the first change
        #[arg(short = 'm', long, required_unless_present = "dry_run")]
        message: Option<String>,
    },
}

pub(super) fn load(vcs: &LocalVcs, revision: &str) -> Result<(ReviewStore, Document, Status)> {
    let reader = vcs.backend.review_reader(&vcs.path, revision)?;
    let doc = reader
        .review_document(&AtomicBool::new(false))?
        .expect("an uncancelled read");
    let store = ReviewStore::new(&jiji_forge::prefs::data_dir());
    let status = store.status(&doc)?;
    Ok((store, doc, status))
}

/// Overview always reads the recorded versions, unlike a command that
/// explicitly snapshots the working copy to review or split a revision.
pub(super) fn summarize_lanes(
    vcs: &LocalVcs,
    snapshot: &jiji_core::RepoSnapshot,
    lanes: &mut [jiji_core::overview::Lane],
    owner: &str,
) -> Result<()> {
    let operation = jiji_core::overview::recorded_operation(snapshot)
        .ok_or(jiji_core::BackendError::StalePreview)?;
    let store = ReviewStore::new(&jiji_forge::prefs::data_dir());
    let cancel = AtomicBool::new(false);
    for change in lanes.iter_mut().flat_map(|lane| &mut lane.changes) {
        change.review =
            change.read_review(&vcs.backend, &vcs.path, operation, &store, owner, &cancel)?;
    }
    Ok(())
}

fn format_status(status: &Status, owner: &str) -> String {
    let mut text = format!(
        "{}  {}  review {} · {owner} · {}/{} files reviewed\n",
        status.change_id,
        status.commit_id,
        status.version,
        status.reviewed(owner),
        status.files.len()
    );
    for f in &status.files {
        let checked = f.reviewed_by(owner);
        let flag = if checked {
            "x"
        } else if f.outdated.iter().any(|s| s == owner) {
            "!"
        } else {
            " "
        };
        let _ = write!(text, "[{flag}] {}", clean(&f.path));
        for h in &f.hunks {
            let done = if h.owners.iter().any(|s| s == owner) {
                "✓"
            } else {
                "·"
            };
            let _ = write!(text, "  {done}{}@{}", h.number, h.range.new_start);
        }
        text.push('\n');
    }
    for path in &status.missing_paths {
        let _ = writeln!(text, "[removed] {}", clean(path));
    }
    for note in &status.notes {
        let where_at = note
            .anchor
            .as_ref()
            .map(|at| {
                format!(
                    " hunk {}{}",
                    at.hunk,
                    at.line
                        .map(|(side, n)| format!(" {side:?} line {n}"))
                        .unwrap_or_default()
                )
            })
            .unwrap_or_default();
        let _ = writeln!(
            text,
            "#{} {}{} · {} · {:?}{} · {}",
            note.id,
            clean(&note.path),
            where_at,
            clean(&note.author),
            note.state,
            if note.resolved { " · resolved" } else { "" },
            clean(&note.body)
        );
    }
    text
}

pub(super) fn execute(vcs: &LocalVcs, args: Args, out: &mut Output) -> Result<i32> {
    let actor = args.agent.map(Actor::Agent).unwrap_or(Actor::Human);
    let owner = actor.name()?;
    let (store, doc, mut status) = load(vcs, &args.revision)?;
    if args.commit.as_ref().is_some_and(|c| c != &status.commit_id)
        || args.if_version.is_some_and(|v| v != status.version)
    {
        return Err(jiji_core::BackendError::StalePreview.into());
    }
    let command = args
        .command
        .unwrap_or(Command::Status { unreviewed: false });
    let action = match command {
        Command::Status { unreviewed } => {
            if unreviewed {
                status.files.retain(|f| !f.reviewed_by(&owner));
            }
            None
        }
        Command::Next { after } => {
            let start = if let Some(after) = after {
                status
                    .files
                    .iter()
                    .position(|f| f.path == after)
                    .ok_or_else(|| Error::usage("The starting file is not in this change."))?
                    + 1
            } else {
                0
            };
            let next = status
                .files
                .iter()
                .cycle()
                .skip(start)
                .take(status.files.len())
                .find(|f| !f.reviewed_by(&owner));
            let text = next
                .map(|f| format!("{}\n", clean(&f.path)))
                .unwrap_or_else(|| "All files reviewed.\n".into());
            out.emit(
                &serde_json::json!({
                    "commit_id": status.commit_id,
                    "version": status.version,
                    "file": next,
                }),
                text,
            )?;
            return Ok(0);
        }
        Command::Notes { open, stale } => {
            status.files.clear();
            status.missing_paths.clear();
            status
                .notes
                .retain(|n| (!open || !n.resolved) && (!stale || n.state == NoteState::Stale));
            None
        }
        Command::Mark(m) => Some(Action::Mark {
            path: m.path,
            hunk: m.hunk,
            reviewed: true,
        }),
        Command::Unmark(m) => Some(Action::Mark {
            path: m.path,
            hunk: m.hunk,
            reviewed: false,
        }),
        Command::Note {
            at,
            message,
            side,
            line,
        } => {
            let side = match side {
                Some(Which::Old) => Side::Old,
                _ => Side::New,
            };
            Some(Action::Note {
                path: at.path,
                anchor: at.hunk.map(|hunk| Anchor {
                    hunk,
                    line: line.map(|n| (side, n)),
                }),
                body: message,
            })
        }
        Command::Resolve { id } => Some(Action::Resolve { id, resolved: true }),
        Command::Reopen { id } => Some(Action::Resolve {
            id,
            resolved: false,
        }),
        Command::Split {
            parallel,
            unreviewed,
            dry_run,
            message,
        } => {
            let selection = status.selection(&owner, !unreviewed);
            if selection.is_empty() || status.selection(&owner, unreviewed).is_empty() {
                return Err(Error::usage(
                    "Split needs both reviewed and unreviewed edits.",
                ));
            }
            if dry_run {
                let kind = if parallel { "siblings" } else { "stack" };
                let mut text = format!("Split plan for {} ({kind})\n", status.commit_id);
                for file in &selection {
                    let _ = writeln!(
                        text,
                        "{}  {}",
                        clean(&file.path),
                        file.hunks
                            .as_ref()
                            .map(|h| format!("{} hunk(s)", h.len()))
                            .unwrap_or_else(|| "whole file".into())
                    );
                }
                out.emit(
                    &serde_json::json!({
                        "commit_id": status.commit_id,
                        "version": status.version,
                        "selection": selection,
                        "parallel": parallel,
                    }),
                    text,
                )?;
            } else {
                let message = message
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| Error::usage("Give the first change a description."))?;
                let _lock = jiji_forge::MutationLock::acquire(&vcs.path)?;
                let result = store.with_version(&doc, status.version, || {
                    if parallel {
                        vcs.backend.split_siblings(
                            &vcs.path,
                            &status.commit_id,
                            &selection,
                            &message,
                            None,
                        )
                    } else {
                        vcs.backend
                            .split_change(&vcs.path, &status.commit_id, &selection, &message)
                    }
                })?;
                out.emit(&result, format!("{}\n", clean(&result.summary)))?;
            }
            return Ok(0);
        }
    };
    if let Some(action) = action {
        let edit = Edit {
            commit_id: status.commit_id,
            version: status.version,
            actor,
            action,
        };
        status = store.edit(&vcs.backend, &args.revision, &doc, edit)?;
    }
    out.emit(&status, format_status(&status, &owner))?;
    Ok(0)
}
