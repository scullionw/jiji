use futures::AsyncReadExt as _;
use jj_lib::conflicts::materialize_tree_value;
use jj_lib::fileset::FilesetExpression;
use jj_lib::revset::RevsetFilterPredicate;

use super::*;
use crate::inspect::{FileKey, History, Revision, Version};

const PREVIEW_LIMIT: usize = 16 << 20;

pub(super) fn revision(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    rev: &str,
) -> Result<Commit, BackendError> {
    // Let jj resolve names, including tags and bookmarks that look like ID
    // prefixes. An ambiguous revision must not select an arbitrary copy.
    let expr =
        resolve_revset_text(workspace, repo.as_ref(), rev).map_err(BackendError::RevsetInvalid)?;
    let ids = collect_revset(expr, repo.as_ref(), 2)?;
    let [id] = ids.as_slice() else {
        return Err(BackendError::RevsetInvalid(
            "Choose exactly one revision".into(),
        ));
    };
    repo.store().get_commit(id).map_err(snapshot_err)
}

fn checked(path: &str) -> Result<&RepoPath, BackendError> {
    if path.is_empty()
        || path
            .split('/')
            .any(|p| matches!(p, "." | ".." | ".git" | ".jj"))
    {
        return Err(snapshot_err("Choose a repository-relative file"));
    }
    RepoPath::from_internal_string(path).map_err(snapshot_err)
}

fn markers(
    workspace: &Workspace,
    repo: &ReadonlyRepo,
    file: &MaterializedFileConflictValue,
) -> Result<Vec<u8>, BackendError> {
    let style = workspace
        .settings()
        .get::<ConflictMarkerStyle>("ui.conflict-marker-style")
        .map_err(|e| BackendError::ConfigInvalid(e.to_string()))?;
    let options = ConflictMaterializeOptions {
        marker_style: style,
        marker_len: Some(choose_materialized_conflict_marker_len(&file.contents)),
        merge: repo.store().merge_options().clone(),
    };
    Ok(materialize_merge_result_to_bytes(&file.contents, &file.labels, &options).into())
}

pub(super) fn version(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    rev: &str,
    path: &str,
) -> Result<Version, BackendError> {
    let commit = revision(workspace, repo, rev)?;
    version_at(workspace, repo, &commit, path)
}

fn version_at(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    path: &str,
) -> Result<Version, BackendError> {
    let file = checked(path)?;
    let tree = commit.tree();
    let entry = tree.path_value(file).block_on().map_err(snapshot_err)?;
    let material = materialize_tree_value(repo.store(), file, entry, tree.labels())
        .block_on()
        .map_err(snapshot_err)?;
    let mut result = Version {
        key: FileKey {
            commit_id: commit.id().hex(),
            path: path.to_owned(),
        },
        bytes: vec![],
        executable: false,
        absent: false,
        conflict: false,
        editable: false,
    };
    let wc = repo.view().get_wc_commit_id(workspace.workspace_name()) == Some(commit.id());
    match material {
        MaterializedTreeValue::File(value) => {
            result.executable = value.executable;
            value
                .reader
                .take(PREVIEW_LIMIT as u64 + 1)
                .read_to_end(&mut result.bytes)
                .block_on()
                .map_err(snapshot_err)?;
        }
        MaterializedTreeValue::Absent => result.absent = true,
        MaterializedTreeValue::FileConflict(value) => {
            result.conflict = true;
            result.executable = value
                .executable
                .ok_or_else(|| snapshot_err("Resolve the executable-bit conflict first"))?;
            if value
                .contents
                .iter()
                .any(|side| side.len() > MAX_DIFF_FILE_BYTES || side.contains(&0))
            {
                return Err(snapshot_err(
                    "Choose whole sides for binary or oversized conflicts",
                ));
            }
            result.bytes = markers(workspace, repo, &value)?;
        }
        _ => {
            return Err(snapshot_err(
                "Only regular files and text conflicts can be inspected",
            ))
        }
    }
    if result.bytes.len() > PREVIEW_LIMIT {
        return Err(snapshot_err("This file exceeds the 16 MiB preview limit"));
    }
    result.editable = (wc || result.conflict)
        && result.bytes.len() <= MAX_DIFF_FILE_BYTES
        && result.text().is_some()
        && check_mutable(workspace, repo.as_ref(), commit, &result.key.commit_id).is_ok()
        && resolve_change_commit_for_mutation(repo, &result.key.commit_id).is_ok();
    Ok(result)
}

pub(super) fn history(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    rev: &str,
    file: &str,
    limit: usize,
) -> Result<History, BackendError> {
    let mut path = checked(file)?.to_owned();
    let mut head = revision(workspace, repo, rev)?.id().clone();
    let mut result = History {
        revisions: Vec::new(),
        truncated: false,
    };
    let limit = limit.clamp(1, 10_000);
    // Use a literal file matcher so punctuation in a path cannot become a
    // revset expression. Restart at a single-parent rename's source path.
    'follow: loop {
        let expr: Arc<ResolvedRevsetExpression> =
            RevsetExpression::commit(head.clone()).ancestors().filtered(
                RevsetFilterPredicate::File(FilesetExpression::file_path(path.clone())),
            );
        let revset = expr.evaluate(repo.as_ref()).map_err(snapshot_err)?;
        for id in revset.iter_blocking() {
            if result.revisions.len() == limit {
                result.truncated = true;
                break 'follow;
            }
            let id = id.map_err(snapshot_err)?;
            let commit = repo.store().get_commit(&id).map_err(snapshot_err)?;
            let mut status = FileStatus::Modified;
            let mut copied = None;
            if commit
                .tree()
                .path_value(&path)
                .block_on()
                .map_err(snapshot_err)?
                .is_absent()
            {
                status = FileStatus::Removed;
            } else if let [parent_id] = commit.parent_ids() {
                let parent = repo.store().get_commit(parent_id).map_err(snapshot_err)?;
                if parent
                    .tree()
                    .path_value(&path)
                    .block_on()
                    .map_err(snapshot_err)?
                    .is_absent()
                {
                    status = FileStatus::Added;
                    let records = change_copy_records(repo, &commit, None)?;
                    if let Some(record) = records.for_target(&path).filter(|r| r.source != path) {
                        status = if commit
                            .tree()
                            .path_value(&record.source)
                            .block_on()
                            .map_err(snapshot_err)?
                            .is_absent()
                        {
                            FileStatus::Renamed
                        } else {
                            FileStatus::Copied
                        };
                        copied = Some((parent_id.clone(), record.source.clone()));
                    }
                }
            }
            result.revisions.push(Revision {
                key: FileKey {
                    commit_id: id.hex(),
                    path: path.as_internal_file_string().to_owned(),
                },
                change_id: display_id(repo.as_ref(), &commit),
                title: commit
                    .description()
                    .lines()
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
                author: author_display(&commit),
                timestamp: format_timestamp(&commit.committer().timestamp),
                status,
                from_path: copied
                    .as_ref()
                    .map(|(_, p)| p.as_internal_file_string().to_owned()),
            });
            if let Some((id, previous)) = copied {
                head = id;
                path = previous;
                continue 'follow;
            }
        }
        break;
    }
    Ok(result)
}

pub(super) fn save(
    workspace: &mut Workspace,
    repo: &Arc<ReadonlyRepo>,
    key: &FileKey,
    text: &str,
) -> Result<MutationOutcome, BackendError> {
    let commit = resolve_change_commit_for_mutation(repo, &key.commit_id)
        .map_err(|_| BackendError::StalePreview)?;
    if commit.id().hex() != key.commit_id {
        return Err(BackendError::StalePreview);
    }
    check_mutable(workspace, repo.as_ref(), &commit, &key.commit_id)?;
    // This is a pinned object. Parsing its ID as a revision again could
    // resolve a bookmark or tag instead of the commit checked above.
    let original = version_at(workspace, repo, &commit, &key.path)?;
    if !original.editable || text.contains('\0') || text.len() > MAX_DIFF_FILE_BYTES {
        return Err(mutation_err(
            "Edit a working-copy text file or a mutable text conflict up to 1 MiB",
        ));
    }
    if original.bytes == text.as_bytes() {
        return Err(mutation_err("No changes to save"));
    }
    let file = checked(&key.path)?;
    let tree = commit.tree();
    if original.conflict {
        let conflict = conflicts::Conflict::read(repo.store(), &tree, &key.commit_id, &key.path)?;
        let marker_len = choose_materialized_conflict_marker_len(&conflict.file.contents);
        let ids = update_from_content(
            &conflict.file.unsimplified_ids,
            repo.store(),
            file,
            text.as_bytes(),
            marker_len,
        )
        .block_on()
        .map_err(mutation_err)?;
        if ids.is_resolved()
            && text.lines().any(|line| {
                let bytes = line.as_bytes();
                bytes.first().is_some_and(|c| {
                    matches!(c, b'<' | b'>' | b'%' | b'|' | b'+' | b'-' | b'=')
                        && bytes.iter().take_while(|b| *b == c).count() >= marker_len
                })
            })
        {
            return Err(mutation_err(
                "The result contains incomplete conflict markers",
            ));
        }
        return conflict.record(workspace, repo, &commit, &key.commit_id, ids, "");
    }
    let Ok(Some(TreeValue::File {
        executable,
        copy_id,
        ..
    })) = tree
        .path_value(file)
        .block_on()
        .map_err(snapshot_err)?
        .into_resolved()
    else {
        return Err(BackendError::StalePreview);
    };
    let id = repo
        .store()
        .write_file(file, &mut text.as_bytes())
        .block_on()
        .map_err(mutation_err)?;
    let mut builder = MergedTreeBuilder::new(tree);
    builder
        .set_or_remove_merge(
            file.to_owned(),
            Merge::normal(TreeValue::File {
                id,
                executable,
                copy_id,
            }),
        )
        .map_err(mutation_err)?;
    let tree = builder.write_tree().block_on().map_err(mutation_err)?;
    let mut tx = repo.start_transaction();
    let new = tx
        .repo_mut()
        .rewrite_commit(&commit)
        .block_on()
        .set_tree(tree)
        .write()
        .block_on()
        .map_err(mutation_err)?;
    let summary = format!("Edited {}", key.path);
    let repo = finish_mutation(workspace, repo, tx, summary.clone())?;
    Ok(MutationOutcome {
        summary,
        operation_id: Some(short_operation_id(repo.op_id())),
        target_change: Some(display_id(repo.as_ref(), &new)),
    })
}
