//! All three file resolution paths re-read the current conflict and record
//! the new file IDs through the same single-transaction rewrite.

use super::*;
use jj_lib::backend::FileId;
use jj_lib::files::{merge_hunks, MergeOptions, MergeResult};

/// Conflicted paths listed per item, capped like `OperationItem` effects.
const MAX_CONFLICT_PATHS: usize = 20;

pub(super) fn inbox(
    mutable_commits: &[Commit],
    wc_commit_id: Option<&CommitId>,
    change_ids: &HashMap<CommitId, String>,
) -> Vec<ConflictItem> {
    // The snapshot is child-first. Visit parents first and retain only the
    // entries shown, without opening any more trees or reading file bytes.
    let mut seen: HashMap<_, (MergedTreeValue, String)> = HashMap::new();
    let mut items: Vec<_> = mutable_commits
        .iter()
        .rev()
        .filter(|commit| commit.has_conflict())
        .map(|commit| {
            let short_id = change_ids.get(commit.id()).cloned();
            let is_wc = Some(commit.id()) == wc_commit_id;
            let summary = if is_wc {
                "The working copy has unresolved file conflicts".to_owned()
            } else {
                let label = commit.description().lines().next().unwrap_or("").trim();
                if label.is_empty() {
                    format!(
                        "Change {} has unresolved file conflicts",
                        short_id.as_deref().unwrap_or("?")
                    )
                } else {
                    format!("\u{201c}{label}\u{201d} has unresolved file conflicts")
                }
            };
            // The tree's own unresolved entries (`jj resolve --list`), not
            // the parent-relative diff: a child inherits its parent's
            // conflict in files the child never touched.
            let mut paths = Vec::new();
            let mut more_paths = 0u32;
            let mut inherited = std::collections::BTreeMap::new();
            for (path, value) in blocking_iter(commit.tree().conflicts()) {
                if paths.len() == MAX_CONFLICT_PATHS {
                    more_paths += 1;
                    continue;
                }
                let file = path.as_internal_file_string().to_owned();
                if let (Ok(value), Some(id)) = (value, &short_id) {
                    // Follow an uninterrupted single-parent chain with
                    // identical terms. A merge can introduce a new conflict.
                    let parent = match commit.parent_ids() {
                        [p] => seen.get(&(p, path.clone())),
                        _ => None,
                    };
                    let origin = if let Some((_, source)) = parent.filter(|(v, _)| *v == value) {
                        inherited.insert(file.clone(), source.clone());
                        source
                    } else {
                        id
                    };
                    seen.insert((commit.id(), path), (value, origin.clone()));
                }
                paths.push(file);
            }
            ConflictItem {
                id: format!("file-{}", short_id.as_deref().unwrap_or("?")),
                kind: ConflictKind::File,
                summary,
                node_id: short_id,
                paths,
                more_paths,
                inherited,
                targets: Vec::new(),
                workspace: None,
            }
        })
        .collect();
    items.reverse();
    items
}

type FileIds = Merge<Option<FileId>>;

pub(super) struct Conflict<'a> {
    pub path: &'a RepoPath,
    pub value: MergedTreeValue,
    pub file: MaterializedFileConflictValue,
    executable: bool,
}

pub(super) fn revision(
    file: &MaterializedFileConflictValue,
    options: &MergeOptions,
) -> Option<String> {
    // Delete/modify conflicts need an explicit file-level deletion choice.
    (file.executable.is_some()
        && file.ids.adds().all(Option::is_some)
        && file.contents.iter().all(|c| {
            c.len() <= MAX_DIFF_FILE_BYTES && !c.contains(&0) && std::str::from_utf8(c).is_ok()
        }))
    .then(|| {
        format!(
            "{:?}/{:?}/{options:?}",
            file.unsimplified_ids, file.executable
        )
    })
}

impl<'a> Conflict<'a> {
    pub fn read(
        store: &Store,
        tree: &MergedTree,
        change_id: &str,
        file_path: &'a str,
    ) -> Result<Self, BackendError> {
        let repo_path = RepoPath::from_internal_string(file_path).map_err(|err| {
            BackendError::MutationFailed(format!("not a valid repository path: {err}"))
        })?;
        let conflict = match pollster::block_on(tree.path_value(repo_path))
            .map_err(snapshot_err)?
            .into_resolved()
        {
            Err(conflict) => conflict,
            Ok(Some(_)) => {
                return Err(BackendError::MutationFailed(format!(
                    "{file_path} has no conflict in {change_id}"
                )))
            }
            Ok(None) => {
                return Err(BackendError::MutationFailed(format!(
                    "{file_path} does not exist in {change_id}"
                )))
            }
        };
        let file = pollster::block_on(try_materialize_file_conflict_value(
            store,
            repo_path,
            &conflict,
            tree.labels(),
        ))
        .map_err(snapshot_err)?
        .ok_or_else(|| {
            BackendError::MutationFailed(format!(
                "the conflict in {file_path} involves something other than normal files \
             (a symlink or a deleted directory); resolve it from the CLI"
            ))
        })?;

        let executable = file.executable.ok_or_else(|| {
            BackendError::MutationFailed(format!(
                "{file_path} has a conflict in its executable bit; resolve it from the CLI"
            ))
        })?;
        Ok(Self {
            path: repo_path,
            value: conflict,
            file,
            executable,
        })
    }

    pub fn two_sides(&self) -> Result<(), BackendError> {
        let n = self.file.ids.num_sides();
        if n != 2 {
            return Err(BackendError::MutationFailed(format!(
                "the conflict in {} has {n} sides; choose sides per region or resolve it from the CLI",
                self.path.as_internal_file_string()
            )));
        }
        Ok(())
    }

    pub fn apply(
        &self,
        store: &Store,
        expected: &str,
        choices: &[Option<RegionChoice>],
    ) -> Result<FileIds, BackendError> {
        let stale = || {
            BackendError::MutationFailed(
                "The conflict changed. Review it again before applying.".into(),
            )
        };
        let file = &self.file;
        if revision(file, store.merge_options()).as_deref() != Some(expected) {
            return Err(stale());
        }
        let MergeResult::Conflict(hunks) = merge_hunks(&file.contents, store.merge_options())
        else {
            return Err(stale());
        };
        if choices.len() != hunks.iter().filter(|h| !h.is_resolved()).count() {
            return Err(stale());
        }
        if choices.iter().all(Option::is_none) {
            return Err(BackendError::MutationFailed(
                "Choose at least one region".into(),
            ));
        }

        // Always copy original bytes, including elided runs and missing final
        // newlines. For a partial resolution, update all terms in lockstep
        // except where a region was deliberately left open.
        let mut result = if choices.iter().all(Option::is_some) {
            Merge::resolved(Vec::new())
        } else {
            file.ids.map(|_| Vec::new())
        };
        let mut picks = choices.iter();
        for hunk in hunks {
            let mut both;
            let bytes = if let Some(bytes) = hunk.as_resolved() {
                bytes.as_slice()
            } else {
                match (hunk.as_slice(), picks.next().copied().flatten()) {
                    (parts, None) => {
                        for (out, part) in (&mut result).into_iter().zip(parts) {
                            out.extend_from_slice(part);
                        }
                        continue;
                    }
                    (parts, Some(RegionChoice::Side(i))) if i < hunk.num_sides() => {
                        parts[2 * i].as_slice()
                    }
                    ([_, base, _], Some(RegionChoice::Base)) => base.as_slice(),
                    ([first, _, second], Some(RegionChoice::Both)) => {
                        both = first.to_vec();
                        if !both.is_empty() && !both.ends_with(b"\n") && !second.is_empty() {
                            both.push(b'\n');
                        }
                        both.extend_from_slice(second);
                        &both
                    }
                    _ => {
                        return Err(BackendError::MutationFailed(
                            "Invalid conflict choice".into(),
                        ))
                    }
                }
            };
            for out in &mut result {
                out.extend_from_slice(bytes);
            }
        }
        let mut originals = file.ids.iter();
        let drop_additions = choices.iter().all(|c| *c == Some(RegionChoice::Base))
            && file.ids.get_remove(0) == Some(&None);
        let ids = result.try_map(|bytes| {
            let absent = originals.next() == Some(&None);
            if bytes.is_empty() && (drop_additions || absent) {
                return Ok(None);
            }
            store
                .write_file(self.path, &mut bytes.as_slice())
                .block_on()
                .map(Some)
                .map_err(mutation_err)
        })?;
        Ok(if ids.is_resolved() {
            ids
        } else {
            file.unsimplified_ids.clone().update_from_simplified(ids)
        })
    }

    pub fn record(
        self,
        workspace: &mut Workspace,
        repo: &Arc<ReadonlyRepo>,
        commit: &Commit,
        change_id: &str,
        ids: FileIds,
        suffix: &str,
    ) -> Result<MutationOutcome, BackendError> {
        let file_path = self.path.as_internal_file_string();
        let summary = if ids.is_resolved() {
            format!("Resolved {file_path} in {change_id}{suffix}")
        } else {
            format!("Partially resolved {file_path} in {change_id} — conflicts remain")
        };
        let value = match ids.into_resolved() {
            Ok(id) => Merge::resolved(id.map(|id| TreeValue::File {
                id,
                executable: self.executable,
                copy_id: self.file.copy_id.unwrap_or_else(CopyId::placeholder),
            })),
            Err(ids) => self.value.with_new_file_ids(&ids),
        };
        let mut tree = MergedTreeBuilder::new(commit.tree());
        tree.set_or_remove_merge(self.path.to_owned(), value)
            .map_err(mutation_err)?;
        let new_tree = tree.write_tree().block_on().map_err(mutation_err)?;
        let mut tx = repo.start_transaction();
        let new_commit = tx
            .repo_mut()
            .rewrite_commit(commit)
            .block_on()
            .set_tree(new_tree)
            .write()
            .block_on()
            .map_err(mutation_err)?;
        let new_repo = finish_mutation(
            workspace,
            repo,
            tx,
            format!("Resolve conflicts in commit {}", commit.id().hex()),
        )?;
        Ok(MutationOutcome {
            operation_id: Some(short_operation_id(new_repo.op_id())),
            summary,
            target_change: Some(display_id(new_repo.as_ref(), &new_commit)),
        })
    }
}

impl JjBackend {
    pub(super) fn resolve_with(
        &self,
        path: &Path,
        change_id: &str,
        file_path: &str,
        suffix: &str,
        select: impl FnOnce(&Conflict, &Store) -> Result<FileIds, BackendError>,
    ) -> Result<MutationOutcome, BackendError> {
        let (_write, mut workspace, repo) = self.load_repo_for_write(path)?;
        let repo = sync_workspace(&mut workspace, repo)?;
        let commit = resolve_change_commit_for_mutation(&repo, change_id)?;
        check_mutable(&workspace, repo.as_ref(), &commit, change_id)?;
        let conflict = Conflict::read(repo.store(), &commit.tree(), change_id, file_path)?;
        let ids = select(&conflict, repo.store())?;
        conflict.record(&mut workspace, &repo, &commit, change_id, ids, suffix)
    }
}
