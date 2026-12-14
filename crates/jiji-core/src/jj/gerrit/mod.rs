//! Upload through the user's jj, then match the exact rewritten commits
//! against advertised patch sets. Update uses one local jj transaction.
mod tracking;
mod transport;

use super::requests::Git;
use super::*;
use crate::gerrit::{Action, Change, Incoming, Outcome, Patch, Preview, Request, Target};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use tracking::{Receipts, Record, Storage};

type Result<T> = std::result::Result<T, BackendError>;

fn likely(url: &str) -> bool {
    crate::request::Project::parse(url).is_some_and(|p| p.host.ends_with(".googlesource.com"))
        || url::Url::parse(url).is_ok_and(|u| u.port() == Some(29418))
}

pub(super) fn detect(
    settings: &UserSettings,
    remotes: &[GitRemote],
    trunk: Option<&str>,
) -> Option<Target> {
    let configured = settings.get_string("gerrit.default-remote").ok();
    let remote = if let Some(configured) = configured {
        configured
    } else {
        let mut hints = remotes
            .iter()
            .filter(|r| likely(&r.url) || r.name == "gerrit");
        if let Some(first) = hints.next() {
            if hints.next().is_some() {
                return None;
            }
            first.name.clone()
        } else if settings.table_keys("gerrit").next().is_some() {
            match remotes {
                [only] => only.name.clone(),
                _ => remotes.iter().find(|r| r.name == "origin")?.name.clone(),
            }
        } else {
            return None;
        }
    };
    let branch = settings
        .get_string("gerrit.default-remote-branch")
        .ok()
        .or_else(|| trunk.map(str::to_owned))
        .unwrap_or_default();
    Some(Target { remote, branch })
}

fn destination(
    ws: &Workspace,
    repo: &ReadonlyRepo,
    request: &Request,
    network: bool,
) -> Result<(Target, GitRemote)> {
    let remotes = git_remotes(repo.store());
    let trunk = resolve_trunk(ws, repo)?;
    let default = detect(
        ws.settings(),
        &remotes,
        trunk.as_ref().map(|t| t.name.as_str()),
    );
    let name = request
        .remote
        .clone()
        .or_else(|| default.as_ref().map(|t| t.remote.clone()))
        .ok_or_else(|| {
            mutation_err("Choose a Gerrit remote or set gerrit.default-remote in jj config.")
        })?;
    let remote = remotes
        .into_iter()
        .find(|r| r.name == name && !name.starts_with('-'))
        .ok_or_else(|| mutation_err("No matching Git remote for Gerrit."))?;
    if remote.push_url.as_ref() != Some(&remote.url) {
        return Err(mutation_err(
            "Use a Gerrit remote with one matching fetch and push URL.",
        ));
    }
    if !network && !(Path::new(&remote.url).is_absolute() || remote.url.starts_with("file://")) {
        return Err(mutation_err("Offline mode only permits local Git remotes."));
    }
    let branch = request
        .branch
        .clone()
        .or_else(|| default.map(|t| t.branch))
        .or_else(|| trunk.map(|t| t.name))
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            mutation_err("Choose a target branch or set gerrit.default-remote-branch.")
        })?;
    validate_branch(&branch)?;
    if branch.contains('%') {
        return Err(mutation_err("A Gerrit branch cannot include push options."));
    }
    Ok((
        Target {
            remote: name,
            branch,
        },
        remote,
    ))
}

fn trailer(text: &str) -> Result<Option<String>> {
    let mut found = None;
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        if !key.eq_ignore_ascii_case("Change-Id") {
            continue;
        }
        let value = value.trim();
        if found.is_some()
            || !value
                .strip_prefix('I')
                .is_some_and(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(mutation_err(
                "Use one valid Gerrit Change-Id trailer or let jj generate it.",
            ));
        }
        found = Some(value.to_owned());
    }
    Ok(found)
}

fn key(c: &Commit) -> Result<String> {
    // jj encodes the 16-byte local change ID with a trailing ASCII "jjid".
    // Verification also reads the real trailer from the uploaded Git object.
    Ok(trailer(c.description())?.unwrap_or_else(|| format!("I{}6a6a6964", c.change_id().hex())))
}

fn resolve(repo: &ReadonlyRepo, id: &str) -> Result<Commit> {
    let id = CommitId::try_from_hex(id).ok_or(BackendError::StalePreview)?;
    repo.store().get_commit(&id).map_err(mutation_err)
}

fn stack(ws: &Workspace, repo: &Arc<ReadonlyRepo>, request: &Request) -> Result<Vec<Commit>> {
    let tip = inspect::revision(ws, repo, &request.revision)?;
    resolve_change_commit_for_mutation(repo, &tip.id().hex())?;
    check_mutable(ws, repo.as_ref(), &tip, &request.revision)?;
    if !matches!(request.action, Action::Upload) {
        return Ok(vec![tip]);
    }
    let immutables = immutable_heads_expression(ws, repo.as_ref())?
        .union(&RevsetExpression::root())
        .ancestors();
    let expression = RevsetExpression::commits(vec![tip.id().clone()])
        .ancestors()
        .minus(&immutables);
    let ids = collect_revset(expression, repo.as_ref(), 257)?;
    if ids.is_empty() || ids.len() > 256 {
        return Err(mutation_err("Select a stack of up to 256 mutable changes."));
    }
    let mut result = Vec::with_capacity(ids.len());
    for id in ids.into_iter().rev() {
        let commit = repo.store().get_commit(&id).map_err(snapshot_err)?;
        if commit.parent_ids().len() != 1 {
            return Err(mutation_err(
                "Upload a linear Gerrit stack. Select a change below the merge.",
            ));
        }
        let unique = resolve_change_commit_for_mutation(repo, &commit.change_id().reverse_hex())?;
        if unique.id() != commit.id() {
            return Err(BackendError::StalePreview);
        }
        result.push(commit);
    }
    Ok(result)
}

fn change(c: &Commit, receipts: &Receipts) -> Result<Change> {
    let gerrit_id = key(c)?;
    let record = receipts.get(&gerrit_id);
    let commit = c.id().hex();
    Ok(Change {
        change: c.change_id().reverse_hex(),
        title: c
            .description()
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned(),
        gerrit_id,
        known: record.and_then(|r| r.patch.clone()),
        latest: None,
        link: record.and_then(|r| r.link.clone()),
        local_edits: record.is_none_or(|r| r.local.as_deref() != Some(&commit)),
        commit,
    })
}

fn cancelled(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Acquire) {
        return Err(mutation_err("Gerrit operation cancelled."));
    }
    Ok(())
}

struct Prepared {
    plan: Preview,
    commits: Vec<Commit>,
    incoming: Option<(MergedTree, Commit)>,
    git: Git,
    receipts: Receipts,
}

pub(super) fn preview(
    backend: &JjBackend,
    path: &Path,
    data: &Path,
    request: &Request,
    network: bool,
    cancel: &AtomicBool,
) -> Result<Preview> {
    let (ws, repo) = backend.load_repo_at_head(path)?;
    Ok(prepare(&ws, &repo, data, request, network, cancel)?.plan)
}

fn prepare(
    ws: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    data: &Path,
    request: &Request,
    network: bool,
    cancel: &AtomicBool,
) -> Result<Prepared> {
    cancelled(cancel)?;
    let (target, remote) = destination(ws, repo, request, network)?;
    let project = tracking::project(ws, &remote, &target.branch)?;
    let receipts = Storage::new(data, &project).read()?;
    let commits = stack(ws, repo, request)?;
    let mut changes = commits
        .iter()
        .map(|c| change(c, &receipts))
        .collect::<Result<Vec<_>>>()?;
    let git = Git::new(ws, repo, network)?;
    let mut numbers: BTreeSet<_> = changes
        .iter()
        .filter_map(|c| c.known.as_ref().map(|p| p.number))
        .collect();
    let explicit = match request.action {
        Action::Update {
            number: Some(number),
        } => {
            if numbers.iter().any(|n| *n != number) {
                return Err(mutation_err("This change tracks another Gerrit number."));
            }
            numbers.insert(number);
            Some(number)
        }
        _ => None,
    };
    let refs = transport::advertised(&git, &target, numbers, cancel)?;
    for c in &mut changes {
        if let Some(n) = explicit.or_else(|| c.known.as_ref().map(|p| p.number)) {
            c.latest = Some(refs.get(&n).ok_or_else(||
                mutation_err(format!("Gerrit did not advertise patch sets for change {n}. Check the project and access.")))?.clone());
        }
    }
    let mut plan = Preview {
        target,
        project,
        changes,
        operation: repo.op_id().hex(),
        action: request.action.clone(),
        incoming: None,
        blockers: vec![],
        warnings: vec![],
        up_to_date: false,
        unverified_first_upload: false,
    };
    let mut incoming = None;
    match request.action {
        Action::Upload => {
            let mut seen = BTreeSet::new();
            for (c, local) in plan.changes.iter().zip(&commits) {
                if !seen.insert(&c.gerrit_id) {
                    plan.blockers
                        .push(format!("Two changes use {}.", c.gerrit_id));
                }
                if local.has_conflict() || c.title.trim().is_empty() {
                    plan.blockers.push(format!(
                        "Resolve conflicts and describe {} before uploading.",
                        &c.change[..8]
                    ));
                }
                if c.latest != c.known {
                    let patch = c.latest.as_ref().unwrap();
                    plan.blockers.push(format!("Gerrit change {} has patch set {}. Update {} from Gerrit before uploading.",
                        patch.number,patch.version,&c.change[..8]));
                }
                // Undo and operation restore can take a change back behind
                // the version that acknowledged a server edit. A matching
                // remote number alone must not authorize that older copy.
                if let Some(id) = receipts.get(&c.gerrit_id).and_then(|r| r.local.as_ref()) {
                    if c.local_edits {
                        let baseline =
                            CommitId::try_from_hex(id).ok_or(BackendError::StalePreview)?;
                        if !taken::rewritten_from(repo, local.id(), &baseline)? {
                            plan.blockers.push(format!(
                                "{} no longer includes the version last verified on Gerrit. Update before uploading.", &c.change[..8]
                            ));
                        }
                    }
                }
                if receipts.get(&c.gerrit_id).is_some_and(|r| r.uncertain) {
                    if c.known.is_some() {
                        plan.blockers.push(format!("The last upload of {} was not verified. Update from Gerrit before uploading again.", &c.change[..8]));
                    } else {
                        plan.unverified_first_upload = true;
                        plan.warnings.push(format!(
                            "Search Gerrit for {}. If it exists, update by number. Retry only if no change was created.",
                            c.gerrit_id
                        ));
                    }
                }
            }
            if plan.changes.iter().any(|c| c.known.is_none()) {
                plan.warnings.push("First upload here. If a change already exists on Gerrit, update it by number first to check the current patch set.".to_owned());
            }
            plan.up_to_date =
                plan.blockers.is_empty() && plan.changes.iter().all(|c| !c.local_edits);
            if plan.blockers.is_empty() && !plan.up_to_date {
                transport::upload(ws.workspace_root(), &plan, true, network, cancel)?;
            }
        }
        Action::Update { .. } => {
            let current = &commits[0];
            let selected = &plan.changes[0];
            let patch = selected.latest.as_ref().ok_or_else(|| {
                mutation_err(
                    "Enter the Gerrit change number to check this change for the first time.",
                )
            })?;
            transport::download(&git, &plan.target, patch, cancel)?;
            let remote = resolve(repo, &patch.commit)?;
            if trailer(remote.description())?.as_ref() != Some(&selected.gerrit_id) {
                return Err(mutation_err("This Gerrit patch belongs to another Change-Id. Select its local change or check the trailer."));
            }
            let tree = transplant(repo, current, &remote)?;
            let description = incoming_description(current, &remote)?;
            let (paths, more_paths) = differing_paths(&current.tree(), &tree);
            let descendants = RevsetExpression::commits(vec![current.id().clone()])
                .descendants()
                .evaluate(repo.as_ref())
                .map_err(snapshot_err)?
                .iter_blocking()
                .try_fold(0usize, |n, id| id.map(|_| n + 1))
                .map_err(snapshot_err)?
                .saturating_sub(1);
            let replaces_local =
                selected.local_edits && (!paths.is_empty() || description != current.description());
            if replaces_local {
                plan.warnings.push("Update replaces this change’s local edits and description, then rebases descendants. Undo restores the previous local version.".into());
            }
            if tree.has_conflict() {
                plan.warnings
                    .push("Applying this patch to the local parent will leave conflicts.".into());
            }
            plan.up_to_date = selected.latest == selected.known
                && !selected.local_edits
                && !receipts
                    .get(&selected.gerrit_id)
                    .is_some_and(|r| r.uncertain);
            plan.incoming = Some(Incoming {
                replaces_local,
                description,
                paths,
                more_paths,
                conflicts: tree.has_conflict(),
                descendants,
            });
            incoming = Some((tree, remote));
        }
    }
    cancelled(cancel)?;
    Ok(Prepared {
        plan,
        commits,
        incoming,
        git,
        receipts,
    })
}

fn incoming_description(current: &Commit, remote: &Commit) -> Result<String> {
    if trailer(current.description())?.is_some() {
        return Ok(remote.description().to_owned());
    }
    // A transient trailer stays transient on the user's local change.
    let text = remote
        .description()
        .lines()
        .filter(|line| {
            !line
                .split_once(':')
                .is_some_and(|(key, _)| key.eq_ignore_ascii_case("Change-Id"))
        })
        .collect::<Vec<_>>()
        .join("\n");
    Ok(complete_newline(text.trim_end()))
}

fn transplant(repo: &ReadonlyRepo, local: &Commit, incoming: &Commit) -> Result<MergedTree> {
    let ([here], [there]) = (local.parent_ids(), incoming.parent_ids()) else {
        return Err(mutation_err(
            "Updating a Gerrit merge requires a manual rebase.",
        ));
    };
    if here == there {
        return Ok(incoming.tree());
    }
    let parent = |id| {
        repo.store()
            .get_commit(id)
            .map(|c| c.tree())
            .map_err(mutation_err)
    };
    let base = parent(there)?;
    let onto = parent(here)?;
    if base.tree_ids() == onto.tree_ids() {
        return Ok(incoming.tree());
    }
    MergedTree::merge(Merge::from_vec(vec![
        (onto, "local parent".into()),
        (base, "Gerrit parent".into()),
        (incoming.tree(), "Gerrit patch".into()),
    ]))
    .block_on()
    .map_err(mutation_err)
}

pub(super) fn run(
    backend: &JjBackend,
    path: &Path,
    data: &Path,
    plan: &Preview,
    network: bool,
    cancel: &AtomicBool,
) -> Result<Outcome> {
    if !plan.blockers.is_empty() {
        return Err(mutation_err(plan.blockers.join(" ")));
    }
    let storage = Storage::new(data, &plan.project);
    let _lock = storage.lock()?;
    let (_guard, mut ws, repo) = backend.begin_mutation(path, None)?;
    if repo.op_id().hex() != plan.operation {
        return Err(BackendError::StalePreview);
    }
    let tip = plan.changes.last().ok_or(BackendError::StalePreview)?;
    let request = Request {
        revision: crate::inspect::id_revset(&tip.commit),
        remote: Some(plan.target.remote.clone()),
        branch: Some(plan.target.branch.clone()),
        action: plan.action.clone(),
    };
    let (_, remote) = destination(&ws, &repo, &request, network)?;
    if tracking::project(&ws, &remote, &plan.target.branch)? != plan.project {
        return Err(BackendError::StalePreview);
    }
    let mut fresh = prepare(&ws, &repo, data, &request, network, cancel)?;
    if &fresh.plan != plan || load_head(&ws)?.op_id() != repo.op_id() {
        return Err(BackendError::StalePreview);
    }
    if plan.up_to_date {
        return Ok(Outcome {
            summary: "The recorded patch sets are current.".into(),
            links: vec![],
            warnings: vec![],
            operation: None,
        });
    }
    if let Some((tree, remote)) = fresh.incoming.take() {
        let change = &plan.changes[0];
        let patch = change.latest.clone().ok_or(BackendError::StalePreview)?;
        let current = &fresh.commits[0];
        let incoming = plan.incoming.as_ref().ok_or(BackendError::StalePreview)?;
        let summary = format!(
            "Updated {} from Gerrit change {}, patch set {}",
            &change.change[..8],
            patch.number,
            patch.version
        );
        let mut operation = None;
        let mut local = current.id().hex();
        if tree.tree_ids() != current.tree().tree_ids()
            || incoming.description != current.description()
        {
            let mut tx = repo.start_transaction();
            let mut builder = tx
                .repo_mut()
                .rewrite_commit(current)
                .block_on()
                .set_tree(tree)
                .set_description(incoming.description.clone())
                .set_author(remote.author().clone());
            // Undo leaves the previous application in the index. Reapplying
            // the very same patch in one Git timestamp tick would recreate
            // that commit, which jj forbids as a new rewrite.
            if let Some(previous) = fresh
                .receipts
                .get(&change.gerrit_id)
                .filter(|r| r.patch.as_ref() == Some(&patch))
                .and_then(|r| resolve(&repo, r.local.as_deref()?).ok())
                .filter(|c| {
                    c.change_id() == current.change_id()
                        && c.parent_ids() == current.parent_ids()
                        && c.tree().tree_ids() == builder.tree_ids()
                        && c.description() == builder.description()
                })
            {
                let mut committer = builder.committer().clone();
                let last = previous.committer().timestamp.timestamp.0;
                let time = &mut committer.timestamp.timestamp.0;
                *time = (*time).max(last.saturating_add(1000));
                builder = builder.set_committer(committer);
            }
            let rewritten = builder.write().block_on().map_err(mutation_err)?;
            cancelled(cancel)?;
            let result = finish_mutation(&mut ws, &repo, tx, summary.clone())?;
            operation = Some(short_operation_id(result.op_id()));
            local = rewritten.id().hex();
        }
        fresh.receipts.insert(
            change.gerrit_id.clone(),
            Record {
                patch: Some(patch),
                local: Some(local),
                link: change.link.clone(),
                uncertain: false,
            },
        );
        let mut warnings = vec![];
        if let Err(e) = storage.write(&fresh.receipts) {
            warnings.push(format!(
                "Local update succeeded but the Gerrit receipt could not be saved. {e}"
            ));
        }
        return Ok(Outcome {
            summary,
            operation,
            links: change.link.iter().cloned().collect(),
            warnings,
        });
    }
    // Refuse a second attempt after a timeout until the advertised
    // version is reconciled. Failure to record this intent stops the push.
    for change in plan.changes.iter().filter(|c| c.local_edits) {
        fresh
            .receipts
            .entry(change.gerrit_id.clone())
            .or_default()
            .uncertain = true;
    }
    cancelled(cancel)?;
    storage.write(&fresh.receipts)?;
    let links = transport::upload(ws.workspace_root(), plan, false, network, cancel)?;
    let mut warnings = vec![];
    let numbers = links
        .keys()
        .copied()
        .chain(
            plan.changes
                .iter()
                .filter_map(|c| c.known.as_ref().map(|p| p.number)),
        )
        .collect();
    match transport::advertised(&fresh.git, &plan.target, numbers, cancel) {
        Ok(refs) => {
            for patch in refs.values() {
                // jj wrote the transient objects here before pushing. A
                // web edit made immediately afterwards cannot silently
                // become our baseline by fetching it during verification.
                let Ok(uploaded) = resolve(&repo, &patch.commit) else {
                    continue;
                };
                let Ok(Some(id)) = trailer(uploaded.description()) else {
                    continue;
                };
                let Some(local) = plan.changes.iter().position(|c| c.gerrit_id == id) else {
                    continue;
                };
                let change = &plan.changes[local];
                let commit = &fresh.commits[local];
                if change
                    .known
                    .as_ref()
                    .is_some_and(|old| old.number != patch.number)
                    || uploaded.tree().tree_ids() != commit.tree().tree_ids()
                    || incoming_description(commit, &uploaded)
                        .map(|s| s.trim_end() != commit.description().trim_end())
                        .unwrap_or(true)
                {
                    continue;
                }
                fresh.receipts.insert(
                    id,
                    Record {
                        patch: Some(patch.clone()),
                        local: Some(change.commit.clone()),
                        link: links
                            .get(&patch.number)
                            .cloned()
                            .or_else(|| change.link.clone()),
                        uncertain: false,
                    },
                );
            }
        }
        Err(e) => warnings.push(format!(
            "Gerrit accepted the upload but verification failed. {e}"
        )),
    }
    for c in &plan.changes {
        if fresh
            .receipts
            .get(&c.gerrit_id)
            .is_some_and(|r| r.uncertain)
        {
            warnings.push(format!("Could not verify {}. Check Gerrit and update this change by number before uploading again.", &c.change[..8]));
        }
    }
    if let Err(e) = storage.write(&fresh.receipts) {
        warnings.push(format!(
            "Upload succeeded but Gerrit receipts could not be saved. {e}"
        ));
    }
    Ok(Outcome {
        summary: format!(
            "Uploaded to {} for {}",
            plan.target.remote, plan.target.branch
        ),
        links: links.into_values().collect(),
        warnings,
        operation: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_detection_and_change_identity_do_not_match_lookalikes() {
        assert!(likely("ssh://review.example:29418/org/repo"));
        assert!(likely("https://gerrit.googlesource.com/test"));
        assert!(!likely("https://googlesource.com.other.invalid/project"));
        assert!(!likely("https://review.example/path:29418/repo"));
        assert!(trailer("Change-Id: not-a-real-id").is_err());
        let id = format!("I{}", "c".repeat(40));
        assert_eq!(
            trailer(&format!("Title\n\nChange-Id: {id}\n")).unwrap(),
            Some(id.clone())
        );
        assert!(trailer(&format!("Title\n\nChange-Id: {id}\nChange-Id: {id}")).is_err());
    }
}
