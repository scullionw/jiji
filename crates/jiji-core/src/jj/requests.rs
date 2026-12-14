//! Preview through ls-remote, fetch into the object store only, then create
//! a review workspace on that exact object. The shared repo has no new
//! local or remote bookmark and the user's current workspace stays put.
use super::*;
use crate::request::{Preview, Project, Request};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub(super) struct Git {
    options: git::GitSubprocessOptions,
    dir: PathBuf,
    network: bool,
}

impl Git {
    pub(super) fn new(
        workspace: &Workspace,
        repo: &ReadonlyRepo,
        network: bool,
    ) -> Result<Self, BackendError> {
        let mut options =
            git::GitSubprocessOptions::from_settings(workspace.settings()).map_err(mutation_err)?;
        if options.executable_path == Path::new("git") {
            options.executable_path = crate::process::executable("git").map_err(mutation_err)?;
        }
        let dir = git::get_git_backend(repo.store())
            .map_err(mutation_err)?
            .git_repo_path()
            .to_owned();
        Ok(Self {
            options,
            dir,
            network,
        })
    }

    fn run(
        &self,
        args: &[&str],
        timeout: u64,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, BackendError> {
        self.run_bounded(args, timeout, 8192, cancel)
    }

    pub(super) fn run_bounded(
        &self,
        args: &[&str],
        timeout: u64,
        limit: usize,
        cancel: &AtomicBool,
    ) -> Result<Vec<u8>, BackendError> {
        let mut cmd = std::process::Command::new(&self.options.executable_path);
        cmd.envs(&self.options.environment)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .env(
                "GIT_ALLOW_PROTOCOL",
                if self.network {
                    "https:ssh:file:http:git"
                } else {
                    "file"
                },
            )
            .arg("--git-dir")
            .arg(&self.dir)
            .args(args);
        let out = crate::process::run(&mut cmd, None, limit, Duration::from_secs(timeout), cancel)
            .map_err(mutation_err)?;
        if let Some(message) = out.stopped {
            return Err(mutation_err(message));
        }
        if !out.success() {
            return Err(mutation_err(if self.network {
                "Git could not read the review ref. Check the remote, request number and Git credentials. For SSH, verify the host key and load your key into the agent."
            } else {
                "Only local Git remotes are available in offline mode."
            }));
        }
        if out.truncated {
            return Err(mutation_err(
                "Git returned too much data to verify the review ref.",
            ));
        }
        Ok(out.stdout)
    }

    fn advertised(
        &self,
        remote: &str,
        reference: &str,
        cancel: &AtomicBool,
    ) -> Result<String, BackendError> {
        let bytes = self.run(
            &["ls-remote", "--refs", "--", remote, reference],
            30,
            cancel,
        )?;
        let text = std::str::from_utf8(&bytes).map_err(mutation_err)?;
        let (oid, name) = text
            .trim_end()
            .split_once('\t')
            .ok_or_else(|| mutation_err(format!("{remote} does not advertise {reference}.")))?;
        if name != reference
            || !matches!(oid.len(), 40 | 64)
            || CommitId::try_from_hex(oid).is_none()
        {
            return Err(mutation_err(
                "Unexpected Git response while looking up the review head.",
            ));
        }
        Ok(oid.to_owned())
    }
}

pub(super) fn preview(
    backend: &JjBackend,
    path: &Path,
    input: &str,
    remote: Option<&str>,
    network: bool,
    cancel: &AtomicBool,
) -> Result<Preview, BackendError> {
    let request = Request::new(input)?;
    let (workspace, repo) = backend.load_repo_at_head(path)?;
    let remotes = git_remotes(repo.store());
    let selected = request.remote(&remotes, remote)?;
    let reference = request.reference();
    let git = Git::new(&workspace, &repo, network)?;
    let head = git.advertised(&selected.name, &reference, cancel)?;
    let root = workspace.workspace_root();
    let name = request.name();
    let project_name = root.file_name().unwrap_or_default().to_string_lossy();
    let destination = root.with_file_name(format!("{project_name}-{name}"));
    let folders = repo.loader().workspace_store();
    let mut existing = Vec::new();
    for (ws, id) in repo.view().wc_commit_ids() {
        if ws == workspace.workspace_name() {
            continue;
        }
        let Ok(wc) = repo.store().get_commit(id) else {
            continue;
        };
        if id.hex() != head && !wc.parent_ids().iter().any(|id| id.hex() == head) {
            continue;
        }
        if let Ok(Some(path)) = folders.get_workspace_path(ws) {
            existing.push(path);
        }
    }
    Ok(Preview {
        remote: selected.name.clone(),
        project: Project::parse(&selected.url),
        kind: request.kind,
        number: request.number,
        reference,
        head,
        suggested_name: name,
        destination,
        existing,
        origin: selected.url.clone(),
        repository: workspace.repo_path().to_owned(),
    })
}

fn validate(
    workspace: &Workspace,
    repo: &ReadonlyRepo,
    plan: &Preview,
    name: &str,
    destination: &Path,
) -> Result<(), BackendError> {
    if workspace.repo_path() != plan.repository
        || !git_remotes(repo.store())
            .iter()
            .any(|r| r.name == plan.remote && r.url == plan.origin)
    {
        return Err(BackendError::StalePreview);
    }
    if name.trim() != name
        || name.is_empty()
        || name.chars().any(char::is_control)
        || name.contains(['/', '\\', '@'])
    {
        return Err(mutation_err("Choose a workspace name without /, \\ or @."));
    }
    if repo
        .view()
        .get_wc_commit_id(WorkspaceName::new(name))
        .is_some()
    {
        return Err(mutation_err(format!(
            "Workspace {name} already exists. Choose another name."
        )));
    }
    if !destination.is_absolute()
        || destination.file_name().is_none()
        || destination.symlink_metadata().is_ok()
    {
        return Err(mutation_err(
            "Choose the absolute path of a new folder for the workspace.",
        ));
    }
    let parent = destination
        .parent()
        .unwrap()
        .canonicalize()
        .map_err(mutation_err)?;
    // A dotfiles repository can enclose both the current workspace and
    // its new sibling. Still reject paths inside this checkout, another
    // project, or repository metadata (including through a symlink).
    let source = workspace.workspace_root();
    let target = parent.join(destination.file_name().unwrap());
    if parent.starts_with(source)
        || target
            .iter()
            .any(|part| part.eq_ignore_ascii_case(".jj") || part.eq_ignore_ascii_case(".git"))
        || parent.ancestors().any(|dir| {
            !source.starts_with(dir) && (dir.join(".jj").exists() || dir.join(".git").exists())
        })
    {
        return Err(mutation_err(
            "Choose a new folder outside this checkout and other projects.",
        ));
    }
    Ok(())
}

pub(super) fn checkout(
    backend: &JjBackend,
    path: &Path,
    plan: &Preview,
    name: &str,
    destination: &Path,
    network: bool,
    cancel: &AtomicBool,
) -> Result<MutationOutcome, BackendError> {
    let (workspace, repo) = backend.load_repo_at_head(path)?;
    validate(&workspace, &repo, plan, name, destination)?;
    let git = Git::new(&workspace, &repo, network)?;
    // An empty refmap and no destination keep remote-tracking refs and
    // FETCH_HEAD untouched. Recheck the advertisement *after* the download,
    // including when the old commit already happened to be in the store.
    git.run(
        &[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-recurse-submodules",
            "--no-write-fetch-head",
            "--refmap=",
            "--",
            &plan.remote,
            &plan.reference,
        ],
        600,
        cancel,
    )?;
    if git.advertised(&plan.remote, &plan.reference, cancel)? != plan.head {
        return Err(BackendError::StalePreview);
    }
    let (_write, workspace, repo) = backend.begin_mutation(path, None)?;
    validate(&workspace, &repo, plan, name, destination)?;
    let commit_id = CommitId::try_from_hex(&plan.head).ok_or(BackendError::StalePreview)?;
    let commit = repo.store().get_commit(&commit_id).map_err(mutation_err)?;
    if cancel.load(Ordering::Acquire) {
        return Err(mutation_err("Cancelled"));
    }
    create_workspace(&workspace, &repo, name, destination, vec![commit], true)
}
