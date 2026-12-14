//! A portable, network-free diff and an explicitly imported review.
//! A document contains patch context only, never the hidden source gaps.
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use jiji_core::review::{Action, Actor, Edit, ReviewStore};
use jiji_core::snapshot::{ConflictSection, FileDiffContent};
use jiji_core::{BackendError, RepoBackend};
use serde::Deserialize;
use serde_json::json;

use crate::{output::clean, Error, LocalVcs, Output, Result};

const INDEX: &str = include_str!("../../../web/index.html");
const APP: &str = include_str!("../../../web/app.js");
const CSS: &str = include_str!("../../../web/style.css");
const WORKER: &str = include_str!("../../../web/worker.js");
const MAX_EXPORT: usize = 64 * 1024 * 1024;
const MAX_FEEDBACK: u64 = 8 * 1024 * 1024;

#[derive(Debug, clap::Subcommand)]
pub enum Command {
    /// Create a standalone HTML review or a data-only .json bundle
    Export {
        /// New .html or .json file. Choose a location outside this checkout
        output: PathBuf,
        #[arg(short = 'r', long, default_value = "@")]
        revision: String,
        /// Include existing local review notes and ownership (private by default)
        #[arg(long)]
        include_review: bool,
    },
    /// Apply all the decisions in an exported feedback file, or none
    Apply {
        /// Downloaded JSON. Keep it outside the checkout when reviewing @
        input: PathBuf,
        #[arg(short = 'r', long, default_value = "@")]
        revision: String,
        /// Attribute the imported edits to an agent (default "browser")
        #[arg(long, conflicts_with = "human")]
        agent: Option<String>,
        /// Record these decisions as your own human review
        #[arg(long)]
        human: bool,
        /// Check all the edits and show the changes without saving them
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Feedback {
    format: String,
    commit_id: String,
    change_id: String,
    version: u64,
    actions: Vec<Action>,
}

pub(super) fn execute(vcs: &LocalVcs, command: Command, out: &mut Output) -> Result<i32> {
    match command {
        Command::Export {
            revision,
            output,
            include_review,
        } => export(vcs, &revision, &output, include_review, out),
        Command::Apply {
            revision,
            input,
            agent,
            human,
            dry_run,
        } => {
            let actor = if human {
                Actor::Human
            } else {
                Actor::Agent(agent.unwrap_or_else(|| "browser".to_owned()))
            };
            apply(vcs, &revision, &input, actor, dry_run, out)
        }
    }
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}

fn export(
    vcs: &LocalVcs,
    revision: &str,
    output: &Path,
    include_review: bool,
    out: &mut Output,
) -> Result<i32> {
    let html = match output.extension().and_then(|e| e.to_str()) {
        Some("html" | "htm") => true,
        Some("json") => false,
        _ => return Err(Error::usage("Use a new .html or .json file.")),
    };
    let dest = parent(output);
    if revision.trim() == "@" && jiji_core::canonicalize_path(dest)?.starts_with(&vcs.path) {
        return Err(Error::usage(
            "Save the review outside this checkout so the next snapshot of @ stays unchanged.",
        ));
    }
    if output.symlink_metadata().is_ok() {
        return Err(Error::usage("That file already exists. Choose a new path."));
    }
    let reader = vcs
        .backend
        .review_reader(&vcs.path, revision)?
        .resolve_renames()?;
    let doc = reader
        .review_document(&AtomicBool::new(false))?
        .ok_or(BackendError::StalePreview)?;
    let status = ReviewStore::new(&jiji_forge::prefs::data_dir()).status(&doc)?;
    if status.files.len() > 5000 {
        return Err(Error::usage(
            "A browser review supports at most 5,000 files.",
        ));
    }
    let mut file = tempfile::NamedTempFile::new_in(dest)?;
    let (before, after) = INDEX
        .split_once(r#"<script src="./app.js"></script>"#)
        .expect("web entry point");
    if html {
        let before = before
            .replace("connect-src https://api.github.com", "connect-src 'none'")
            .replace("script-src 'self';", "script-src 'unsafe-inline';")
            .replace("worker-src 'self' blob:", "worker-src blob:")
            .replace("style-src 'self' ", "style-src ");
        write!(file, "{before}<style id=\"jiji-style\">{CSS}</style><script id=\"jiji-worker\" type=\"text/plain\">{WORKER}</script><script id=\"jiji-snapshot\" type=\"application/json\">")?;
    }
    let mut wrote = 0usize;
    let mut emit = |text: &str| -> Result<()> {
        // The contents of an application/json element are still raw HTML
        // text. No patch or note can terminate that element.
        let safe = if html && text.contains('<') {
            std::borrow::Cow::Owned(text.replace('<', "\\u003c"))
        } else {
            std::borrow::Cow::Borrowed(text)
        };
        wrote = wrote.saturating_add(safe.len());
        if wrote > MAX_EXPORT {
            return Err(Error::usage(
                "The review is larger than 64 MiB. Export a smaller change.",
            ));
        }
        file.write_all(safe.as_bytes())?;
        Ok(())
    };
    let mut header = serde_json::to_string(&json!({
        "format":"jiji.review/1", "commit_id": &status.commit_id,
        "change_id": &status.change_id, "version": status.version,
        "review": include_review.then_some(&status),
    }))?;
    header.pop();
    emit(&header)?;
    emit(",\"files\":[")?;
    let mut lines = 0usize;
    let mut partial = 0;
    for (i, review) in status.files.iter().enumerate() {
        let mut patch = reader.file(i, false)?;
        if patch.path != review.path {
            return Err(BackendError::StalePreview.into());
        }
        let incomplete = match &mut patch.content {
            FileDiffContent::Text {
                gaps,
                truncated,
                hunks,
            } => {
                lines += hunks.iter().map(|h| h.lines.len()).sum::<usize>();
                gaps.clear();
                *truncated
            }
            FileDiffContent::Conflict {
                sections,
                truncated,
                ..
            } => {
                for section in sections {
                    match section {
                        ConflictSection::Elided { text, .. } => text.clear(),
                        ConflictSection::Resolved { lines: run } => lines += run.len(),
                        ConflictSection::Region { sides } => {
                            lines += sides.iter().map(|side| side.lines.len()).sum::<usize>()
                        }
                    }
                }
                *truncated
            }
            FileDiffContent::TooLarge { .. } | FileDiffContent::Omitted => true,
            _ => false,
        };
        if lines > 600_000 {
            return Err(Error::usage(
                "A browser review supports at most 600,000 patch lines.",
            ));
        }
        partial += incomplete as usize;
        if i != 0 {
            emit(",")?;
        }
        emit(&format!(
            "{{\"reviewHunks\":{},\"diff\":",
            review.hunks.len()
        ))?;
        emit(&serde_json::to_string(&patch)?)?;
        emit("}")?;
    }
    emit("]}")?;
    if html {
        write!(file, "</script><script>{APP}</script>{after}")?;
    }
    file.as_file().sync_all()?;
    file.persist_noclobber(output).map_err(|e| e.error)?;
    let count = status.files.len();
    out.emit(&json!({"path":output,"files":count,"partial":partial,"commit_id":status.commit_id,"version":status.version}),
        format!("Exported {count} files ({partial} partial) to {}.\n", clean(&output.display().to_string())))?;
    Ok(0)
}

fn apply(
    vcs: &LocalVcs,
    revision: &str,
    input: &Path,
    actor: Actor,
    dry_run: bool,
    out: &mut Output,
) -> Result<i32> {
    // Even a dry run snapshots @. Check both the directory entry and
    // the resolved file before a misplaced download can invalidate itself.
    if revision.trim() == "@"
        && (jiji_core::canonicalize_path(parent(input))?.starts_with(&vcs.path)
            || jiji_core::canonicalize_path(input)?.starts_with(&vcs.path))
    {
        return Err(Error::usage(
            "Move the feedback file outside this checkout and retry. If jj already snapshotted it, export a fresh review.",
        ));
    }
    let mut bytes = Vec::new();
    std::fs::File::open(input)?
        .take(MAX_FEEDBACK + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FEEDBACK {
        return Err(Error::usage("Feedback exceeds 8 MiB."));
    }
    let f: Feedback = serde_json::from_slice(&bytes)?;
    if f.format != "jiji.feedback/1" || !(1..=10_000).contains(&f.actions.len()) {
        return Err(Error::usage(
            "Expected Jiji feedback with 1 to 10,000 decisions.",
        ));
    }
    let owner = actor.name()?;
    let (store, doc, before) = crate::review::load(vcs, revision)?;
    if before.commit_id != f.commit_id
        || before.change_id != f.change_id
        || before.version != f.version
    {
        return Err(BackendError::StalePreview.into());
    }
    let mut text = format!(
        "{} decisions as {owner} on {}.\n",
        f.actions.len(),
        &f.commit_id[..12]
    );
    for action in &f.actions {
        // Imported data can never alter existing notes or choose an identity.
        if matches!(action, Action::Resolve { .. }) {
            return Err(Error::usage(
                "Imported feedback may only mark files or hunks and add notes.",
            ));
        }
        text.push_str(&clean(&serde_json::to_string(action)?));
        text.push('\n');
    }
    f.version
        .checked_add(f.actions.len() as u64)
        .ok_or_else(|| Error::usage("Invalid review version."))?;
    let edits = f.actions.iter().enumerate().map(|(index, action)| Edit {
        commit_id: f.commit_id.clone(),
        version: f.version + index as u64,
        actor: actor.clone(),
        action: action.clone(),
    });
    let after = store.edit_many(&vcs.backend, revision, &doc, edits, dry_run)?;
    text.push_str(if dry_run {
        "Preview only. No feedback saved.\n"
    } else {
        "Saved local feedback.\n"
    });
    out.emit(&json!({"commit_id":f.commit_id,"version":after.version,"actor":owner,"actions":f.actions,"dry_run":dry_run}),text)?;
    Ok(0)
}
