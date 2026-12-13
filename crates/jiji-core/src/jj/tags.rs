//! Tag editing and publication. Remote writes carry a lease. Never turn
//! a "publish" gesture into replacement of an existing release.

use super::*;
use crate::tags::{Action, Destination, Index, Remote, Tag};

pub(super) fn index(repo: &ReadonlyRepo) -> Index {
    let view = repo.view();
    let ids = |target: &RefTarget| target.present_adds().map(|id| id.hex()).collect::<Vec<_>>();
    let tags = view
        .tags()
        .filter_map(|(name, values)| {
            let local = ids(values.local_target);
            let remotes = values
                .remote_refs
                .iter()
                .filter(|(n, r)| *n != REMOTE_NAME_FOR_LOCAL_GIT_REPO && r.target.is_present())
                .map(|(n, r)| Remote {
                    name: n.as_str().into(),
                    tracked: r.state == RemoteRefState::Tracked,
                    targets: ids(&r.target),
                })
                .collect::<Vec<_>>();
            (!local.is_empty() || !remotes.is_empty()).then(|| Tag {
                name: name.as_str().to_owned(),
                conflicted: !values.local_target.is_resolved(),
                local,
                remotes,
            })
        })
        .collect();
    let destinations = git_remotes(repo.store())
        .into_iter()
        .filter_map(|r| {
            Some(Destination {
                name: r.name,
                address: r.push_url?,
            })
        })
        .collect();
    Index {
        operation_id: short_operation_id(repo.op_id()),
        tags,
        destinations,
    }
}

fn validate(name: &str) -> Result<(), BackendError> {
    if name.starts_with('-')
        || name.is_empty()
        || name.chars().any(char::is_control)
        || gix::validate::reference::name(format!("refs/tags/{name}").as_str().into()).is_err()
    {
        return Err(mutation_err("Enter a valid Git tag name, such as v1.0.0."));
    }
    Ok(())
}

fn send(
    workspace: &Workspace,
    tx: &mut Transaction,
    remote: &str,
    name: &RefName,
    update: MergeDiff<Option<CommitId>>,
) -> Result<(), BackendError> {
    let to = RemoteName::new(remote);
    check_commits_ready_to_push(workspace, tx.repo(), to, &[(name.as_str(), update.clone())])?;
    let options =
        git::GitSubprocessOptions::from_settings(workspace.settings()).map_err(mutation_err)?;
    let targets = git::GitPushRefTargets {
        bookmarks: vec![],
        tags: vec![(name.to_owned(), update)],
    };
    let stats = git::push_refs(
        tx.repo_mut(),
        options,
        to,
        &targets,
        &mut QuietGitCallback,
        &git::GitPushOptions::default(),
    )
    .map_err(|_| {
        mutation_err(format!(
            "Could not update the tag on {remote}. Check access and fetch again."
        ))
    })?;
    if stats.pushed.len() != 1 || !stats.remote_rejected.is_empty() || !stats.rejected.is_empty() {
        return Err(mutation_err(format!(
            "The tag changed on {remote} or the server refused it. Fetch and check the release."
        )));
    }
    Ok(())
}

pub(super) fn apply(
    workspace: &mut Workspace,
    repo: Arc<ReadonlyRepo>,
    name: &str,
    action: &Action,
) -> Result<MutationOutcome, BackendError> {
    validate(name)?;
    let tag = RefName::new(name);
    let local = repo.view().get_local_tag(tag);
    let mut tx = repo.start_transaction();
    let mut done = Vec::new();
    let summary = match action {
        Action::Create { revision } | Action::Move { revision } => {
            let new = matches!(action, Action::Create { .. });
            if new && local.is_present() {
                return Err(mutation_err(
                    "That tag already exists. Choose Move to change its target.",
                ));
            }
            if !new && local.is_absent() {
                return Err(mutation_err("The local tag is missing."));
            }
            let commit = resolve_change_commit_for_mutation(&repo, revision)?;
            if commit.id() == repo.store().root_commit_id() {
                return Err(mutation_err("The root commit cannot be tagged."));
            }
            if local.as_normal() == Some(commit.id()) {
                return Err(mutation_err("The tag already points to this change."));
            }
            if !new {
                // Replacing a signed or annotated tag with a lightweight
                // tag would silently lose its metadata.
                if let Ok(backend) = git::get_git_backend(repo.store()) {
                    let git = backend.git_repo();
                    let reference = git
                        .try_find_reference(format!("refs/tags/{name}").as_str())
                        .map_err(mutation_err)?;
                    if let Some(reference) = reference {
                        let oid = reference
                            .try_id()
                            .ok_or_else(|| mutation_err("Cannot move a symbolic tag."))?;
                        if oid.object().map_err(mutation_err)?.kind == gix::object::Kind::Tag {
                            return Err(mutation_err(
                                "Move annotated tags in Git to preserve the message or signature.",
                            ));
                        }
                    }
                }
            }
            tx.repo_mut()
                .set_local_tag_target(tag, RefTarget::normal(commit.id().clone()));
            format!(
                "{} tag {name} at {}",
                if new { "Created" } else { "Moved" },
                short_commit_id(repo.as_ref(), commit.id())
            )
        }
        Action::DeleteLocal => {
            if local.is_absent() {
                return Err(mutation_err("The local tag is missing."));
            }
            tx.repo_mut().set_local_tag_target(tag, RefTarget::absent());
            format!("Deleted local tag {name}")
        }
        Action::Publish(destination) => {
            let catalog = index(&repo);
            if !catalog.destinations.contains(destination) {
                return Err(BackendError::StalePreview);
            }
            let remote = RemoteName::new(&destination.name);
            if repo
                .view()
                .get_remote_tag(tag.to_remote_symbol(remote))
                .target
                .is_present()
            {
                return Err(mutation_err(
                    "A published tag already exists there. Jiji will not replace it.",
                ));
            }
            let id = local
                .as_normal()
                .ok_or_else(|| mutation_err("Choose an unambiguous local tag."))?;
            send(
                workspace,
                &mut tx,
                &destination.name,
                tag,
                MergeDiff {
                    before: None,
                    after: Some(id.clone()),
                },
            )?;
            format!("Published tag {name} on {}", destination.name)
        }
        Action::DeletePublished(destinations) => {
            let catalog = index(&repo);
            let state = catalog
                .tags
                .iter()
                .find(|t| t.name == name)
                .ok_or(BackendError::StalePreview)?;
            let actual = catalog.tracked(state).map_err(mutation_err)?;
            if *destinations != actual {
                return Err(BackendError::StalePreview);
            }
            let id = local
                .as_normal()
                .ok_or_else(|| mutation_err("Choose an unambiguous local tag."))?;
            // Keep the local tag until every remote accepts the deletion.
            // Persist any partial successes and name them for recovery.
            for dest in destinations {
                if let Err(error) = send(
                    workspace,
                    &mut tx,
                    &dest.name,
                    tag,
                    MergeDiff {
                        before: Some(id.clone()),
                        after: None,
                    },
                ) {
                    if done.is_empty() {
                        return Err(error);
                    }
                    let sites = done.join(", ");
                    finish_mutation(
                        workspace,
                        &repo,
                        tx,
                        format!("delete tag {name} on {sites}"),
                    )?;
                    return Err(mutation_err(format!(
                        "{error} Deleted on {sites}. Kept the local tag."
                    )));
                }
                done.push(dest.name.clone());
            }
            tx.repo_mut().set_local_tag_target(tag, RefTarget::absent());
            format!("Deleted tag {name} locally and on {}", done.join(", "))
        }
    };
    if !matches!(action, Action::Publish(_)) && git::get_git_backend(repo.store()).is_ok() {
        let stats = git::export_some_refs(tx.repo_mut(), |kind, symbol| {
            matches!(kind, git::GitRefKind::Tag) && symbol.name == tag
        })
        .map_err(mutation_err)?;
        if !stats.failed_tags.is_empty() {
            let remote = if done.is_empty() {
                String::new()
            } else {
                format!(" Already deleted on {}.", done.join(", "))
            };
            return Err(mutation_err(format!(
                "Could not update refs/tags/{name} in Git.{remote} Refresh and check the name."
            )));
        }
    }
    let new = finish_mutation(workspace, &repo, tx, summary.clone())?;
    Ok(MutationOutcome {
        operation_id: Some(short_operation_id(new.op_id())),
        summary,
        target_change: None,
    })
}
