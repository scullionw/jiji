//! The CLI and opt-in MCP tools share the exact same workspace boundary.
use crate::{Error, LocalVcs, Result};
use jiji_core::{
    control::{self, Action, Request},
    RepoBackend,
};

#[derive(Debug, clap::Subcommand)]
pub enum Navigation {
    /// Activate this workspace in the running application
    Open,
    /// Read the selected change and file in this workspace
    Selection,
    /// Jump to a change and optionally one of its modified files
    Select {
        #[arg(default_value = "@")]
        revision: String,
        #[arg(long)]
        file: Option<String>,
        /// Refuse a revision that no longer matches a review
        #[arg(long)]
        commit_id: Option<String>,
    },
    /// Apply a temporary log filter in the desktop
    Revset { expression: String },
    /// Show the cross-repository overview
    Overview,
}

pub fn send(vcs: &LocalVcs, navigation: Navigation) -> Result<serde_json::Value> {
    let action = match navigation {
        Navigation::Selection => Action::Selection,
        Navigation::Overview => Action::Overview,
        Navigation::Open => Action::Open,
        Navigation::Revset { expression } => Action::Revset { expression },
        Navigation::Select {
            revision,
            file,
            commit_id,
        } => {
            let reader = vcs.backend.review_reader(&vcs.path, &revision)?;
            let commit = reader.commit_id();
            if commit_id.is_some_and(|expected| expected != commit) {
                return Err(jiji_core::BackendError::StalePreview.into());
            }
            if let Some(path) = &file {
                let reader = reader.resolve_renames()?;
                if !(0..reader.file_count()).any(|i| reader.path(i) == Some(path.as_str())) {
                    return Err(Error::usage("Choose a path changed in this revision."));
                }
            }
            Action::Select { commit, path: file }
        }
    };
    let request = Request {
        root: vcs.path.clone(),
        action,
    };
    control::request(&jiji_forge::prefs::data_dir(), request)
        .map_err(|e| {
            Error::new(
                "desktop_offline",
                format!(
                    "Open Jiji with the same data directory and enable desktop navigation. {e}"
                ),
            )
        })?
        .map_err(|e| Error::new("desktop_refused", e))
}
