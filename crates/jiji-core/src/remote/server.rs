use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::de::DeserializeOwned;

use crate::snapshot::SnapshotView;
use crate::{JjBackend, RepoBackend, RepoSnapshot};

use super::wire::{self, reply, Request, VERSION};
use super::{backend, diff, failed, Folder, Result};

pub(super) fn parse<T: DeserializeOwned>(args: serde_json::Value) -> Result<T> {
    serde_json::from_value(args).map_err(failed)
}

fn folder(raw: &str) -> Result<PathBuf> {
    if raw.chars().any(char::is_control) {
        return Err(failed("Enter a folder without control characters."));
    }
    let path = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        let home = std::env::home_dir().ok_or_else(|| failed("Enter an absolute path."))?;
        if raw == "~" {
            home
        } else {
            home.join(raw.strip_prefix("~/").unwrap_or(raw))
        }
    };
    let path = crate::canonicalize_path(path).map_err(failed)?;
    if !path.is_dir()
        || path
            .to_str()
            .is_none_or(|p| p.chars().any(char::is_control))
    {
        return Err(failed("Choose a folder with a UTF-8 path."));
    }
    Ok(path)
}

fn browse(root: &Path) -> Result<Folder> {
    let mut children = Vec::new();
    let mut truncated = false;
    for item in root.read_dir().map_err(failed)?.flatten() {
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if matches!(name.as_str(), ".jj" | ".git")
            || name.chars().any(char::is_control)
            || !item.path().is_dir()
        {
            continue;
        }
        if children.len() >= 4096 {
            truncated = true;
            break;
        }
        children.push((name, item.path().display().to_string()));
    }
    children.sort_unstable_by_key(|(name, _)| (name.starts_with('.'), name.to_lowercase()));
    let jj = root.join(".jj").is_dir();
    let git = root.join(".git").is_dir();
    let can_init = !jj
        && (git
            || !root.ancestors().any(|p| {
                [".git", ".jj"]
                    .iter()
                    .any(|n| p.join(n).symlink_metadata().is_ok())
            }));
    Ok(Folder {
        path: root.display().to_string(),
        parent: root.parent().map(|p| p.display().to_string()),
        children,
        truncated,
        jj,
        git,
        can_init,
    })
}

#[derive(Default)]
struct Service {
    hello: bool,
    root: Option<PathBuf>,
    backend: JjBackend,
    readers: diff::Readers,
    previous: Option<RepoSnapshot>,
    generation: u64,
}

impl Service {
    fn dispatch(&mut self, request: Request) -> Result<Vec<u8>> {
        let method = request.method.as_str();
        if !self.hello {
            if method != "hello" || parse::<u32>(request.args)? != VERSION {
                return Err(failed("Use matching Jiji versions on both machines."));
            }
            self.hello = true;
            return reply((
                VERSION,
                format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            ));
        }
        let Some(path) = &self.root else {
            if !matches!(method, "browse" | "select" | "initialize") {
                return Err(failed("Choose a workspace first."));
            }
            let root = folder(&parse::<String>(request.args)?)?;
            if method == "browse" {
                return reply(browse(&root)?);
            }
            if method == "initialize" {
                self.backend.init_remote(&root)?;
            }
            if !root.join(".jj").is_dir() {
                return Err(failed(
                    "Choose a jj workspace or initialize this folder first.",
                ));
            }
            let answer = reply(&root)?;
            self.root = Some(root);
            return Ok(answer);
        };
        // There is no path argument after select. A changed symlink or
        // directory must not silently redirect an existing connection.
        if crate::canonicalize_path(path).as_ref().ok() != Some(path) {
            return Err(failed("The remote workspace moved. Reopen it."));
        }
        match method {
            "graph" => {
                let (view, extra, sync, known): (Option<SnapshotView>, usize, bool, Option<u64>) =
                    parse(request.args)?;
                let mut graph = self
                    .backend
                    .graph_snapshot(path, view.as_ref(), extra, sync)?;
                // No remote OS action or forge URL becomes a local action.
                graph.resolve_tool = None;
                graph.gerrit = None;
                graph.git_remotes.clear();
                for workspace in &mut graph.workspaces {
                    workspace.path = None;
                }
                if self.previous.as_ref() != Some(&graph) {
                    self.previous = Some(graph);
                    self.generation += 1;
                }
                let changed = known != Some(self.generation);
                reply((self.generation, self.previous.as_ref().filter(|_| changed)))
            }
            "tag" => {
                let (name, action, expected): (String, crate::tags::Action, String) =
                    parse(request.args)?;
                if matches!(
                    action,
                    crate::tags::Action::Publish(_) | crate::tags::Action::DeletePublished(_)
                ) {
                    return Err(failed("Publish tags directly on the host."));
                }
                let backend = self.backend.for_remote_write(
                    request
                        .expected
                        .ok_or_else(|| failed("Missing operation."))?,
                );
                reply(backend.update_tag(path, &name, &action, &expected)?)
            }
            "merge" => {
                let (parents, description, move_bookmarks): (Vec<String>, String, Vec<String>) =
                    parse(request.args)?;
                let backend = self.backend.for_remote_write(
                    request
                        .expected
                        .ok_or_else(|| failed("Missing operation."))?,
                );
                reply(backend.new_merge_change(
                    path,
                    &crate::snapshot::NewMergeRequest {
                        parents: &parents,
                        description: &description,
                        move_bookmarks: &move_bookmarks,
                    },
                )?)
            }
            "metadata" => {
                let (change, edit): (&str, crate::snapshot::MetadataEdit<'_>) =
                    serde::Deserialize::deserialize(&request.args).map_err(failed)?;
                let backend = self.backend.for_remote_write(
                    request
                        .expected
                        .ok_or_else(|| failed("Missing operation."))?,
                );
                reply(backend.edit_metadata(path, change, edit)?)
            }
            "diff" => self
                .readers
                .dispatch(&self.backend, path, parse(request.args)?),
            _ => backend::dispatch(&self.backend, path, request),
        }
    }
}

/// Run only on the stdin/stdout of a single SSH session. No socket listener
/// or long-lived repository process remains after the connection closes.
pub fn serve(input: impl Read, output: impl Write) -> io::Result<()> {
    let mut service = Service::default();
    wire::serve(input, output, |request| service.dispatch(request))
}
