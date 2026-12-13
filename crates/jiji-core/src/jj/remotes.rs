//! Remote choice shared by fetch and the advertisement-only reader.
use std::collections::BTreeMap;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::*;

pub(super) fn choose(
    settings: &UserSettings,
    store: &Store,
    remotes: Option<&[String]>,
) -> Result<Vec<jj_lib::ref_name::RemoteNameBuf>, BackendError> {
    let all_remotes = git::get_all_remote_names(store).map_err(|err| {
        BackendError::MutationFailed(format!("could not list git remotes: {err}"))
    })?;

    // Which remotes to fetch, kept in remote-listing order — the CLI's
    // op description follows `get_all_remote_names`, not the order the
    // names were asked for in (pinned empirically: `git.fetch =
    // ["upstream", "mirror"]` records `…remote(s) mirror, upstream`).
    let matching: Vec<&RemoteName> = match remotes {
        Some(names) => {
            let mut wanted: Vec<&str> = Vec::new();
            for raw in names {
                let name = raw.trim();
                if name.is_empty() || wanted.contains(&name) {
                    continue;
                }
                // Curated deviation: an explicitly-named remote that
                // does not exist refuses (the CLI warns "No matching
                // remotes" and continues) — from an explicit action
                // that is a stale plan.
                if !all_remotes.iter().any(|r| r.as_str() == name) {
                    return Err(BackendError::MutationFailed(format!(
                        "there is no git remote named \u{201c}{name}\u{201d}"
                    )));
                }
                wanted.push(name);
            }
            all_remotes
                .iter()
                .map(AsRef::as_ref)
                .filter(|r: &&RemoteName| wanted.contains(&r.as_str()))
                .collect()
        }
        None => {
            let expr = default_remotes(settings, "git.fetch", &all_remotes)?;
            let matcher = expr.to_matcher();
            // CLI parity: a configured name with no matching remote
            // only warns — a `git.fetch` entry pointing at a removed
            // remote must not break the background cadence.
            for name in expr.exact_strings() {
                if all_remotes.iter().all(|r| r.as_str() != name) {
                    tracing::warn!(
                        remote = name,
                        "git.fetch names a remote that does not exist"
                    );
                }
            }
            all_remotes
                .iter()
                .map(AsRef::as_ref)
                .filter(|r: &&RemoteName| matcher.is_match(r.as_str()))
                .collect()
        }
    };
    if matching.is_empty() {
        return Err(BackendError::MutationFailed(
            "there are no git remotes to fetch from".to_owned(),
        ));
    }

    Ok(matching.into_iter().map(ToOwned::to_owned).collect())
}

pub(super) fn check(
    settings: &UserSettings,
    repo: &ReadonlyRepo,
    remotes: Option<&[String]>,
) -> Result<Vec<RemoteCheck>, BackendError> {
    let chosen = choose(settings, repo.store(), remotes)?;
    let git_repo = git::get_git_backend(repo.store())
        .map_err(mutation_err)?
        .git_repo();
    let options = git::GitSubprocessOptions::from_settings(settings).map_err(mutation_err)?;
    let program = if options.executable_path == Path::new("git") {
        crate::process::executable("git").map_err(mutation_err)?
    } else {
        options.executable_path
    };
    let mut checks = Vec::new();
    for remote in &chosen {
        let name = remote.as_str();
        let expression = match remote_fetch_expression(settings, remote, "fetch-bookmarks")? {
            Some(expr) => expr,
            None => {
                load_default_fetch_bookmarks(remote, &git_repo)
                    .map_err(mutation_err)?
                    .1
            }
        };
        let matcher = expression.to_matcher();
        let mut command = std::process::Command::new(&program);
        command
            .envs(&options.environment)
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_OPTIONAL_LOCKS", "0")
            .arg("--git-dir")
            .arg(git_repo.git_dir())
            .args(["ls-remote", "--refs", "--heads", "--", name]);
        let output = crate::process::run(
            &mut command,
            None,
            16 * 1024 * 1024,
            Duration::from_secs(30),
            &AtomicBool::new(false),
        )
        .map_err(mutation_err)?;
        // Git diagnostics may include credentials embedded in the remote URL.
        if !output.success() || output.truncated {
            let reason = output.stopped.unwrap_or(if output.truncated {
                "too many advertised refs"
            } else {
                "check the connection and Git credentials"
            });
            return Err(BackendError::MutationFailed(format!(
                "Could not check {name} · {reason}"
            )));
        }
        let mut imported: BTreeMap<&str, Option<String>> = repo
            .view()
            .remote_bookmarks(remote)
            .filter(|(branch, r)| r.target.is_present() && matcher.is_match(branch.as_str()))
            .map(|(branch, r)| (branch.as_str(), r.target.as_normal().map(|id| id.hex())))
            .collect();
        let mut result = RemoteCheck {
            remote: name.to_owned(),
            ..Default::default()
        };
        let text = std::str::from_utf8(&output.stdout)
            .map_err(|_| mutation_err("A remote branch is not valid UTF-8"))?;
        for line in text.lines() {
            let Some((oid, branch)) = line.split_once("\trefs/heads/") else {
                return Err(mutation_err("Unexpected git ls-remote output"));
            };
            if branch.is_empty()
                || !matches!(oid.len(), 40 | 64)
                || !oid.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err(mutation_err("Invalid remote branch or object ID"));
            }
            if matcher.is_match(branch) {
                match imported.remove(branch) {
                    None => result.added.push(branch.to_owned()),
                    Some(id) if id.as_deref() != Some(oid) => result.moved.push(branch.to_owned()),
                    _ => {}
                }
            }
        }
        result.removed = imported.into_keys().map(str::to_owned).collect();
        checks.push(result);
    }
    Ok(checks)
}
