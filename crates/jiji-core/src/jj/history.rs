//! Reading a change's evolution, attributing lines and searching history.

use super::*;
use jj_lib::annotate::FileAnnotator;

/// `jj evolog`: the change's current commit followed by the predecessors
/// it was rewritten from, newest first, each annotated with the operation
/// that recorded it when the op walk still knows it (entries reconstructed
/// from legacy commit metadata carry no operation).
pub(super) fn build_change_evolog(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
) -> Result<ChangeEvolog, BackendError> {
    let commit = resolve_change_commit(repo, change_id)?;
    let mut entries = Vec::new();
    let mut truncated = false;
    for entry in blocking_iter(evolution::walk_predecessors(repo, std::slice::from_ref(commit.id()))) {
        if entries.len() >= MAX_EVOLOG_ENTRIES {
            truncated = true;
            break;
        }
        let entry = entry.map_err(snapshot_err)?;
        let (op_id, op_description, op_timestamp) = match &entry.operation {
            Some(op) => {
                let metadata = op.metadata();
                (
                    Some(short_operation_id(op.id())),
                    Some(metadata.description.clone()),
                    Some(format_timestamp(&metadata.time.end)),
                )
            }
            None => (None, None, None),
        };
        entries.push(EvologEntry {
            commit_id: short_commit_id(repo.as_ref(), entry.commit.id()),
            description: entry.commit.description().trim().to_owned(),
            author: author_display(&entry.commit),
            timestamp: format_timestamp(&entry.commit.committer().timestamp),
            op_id,
            op_description,
            op_timestamp,
        });
    }
    Ok(ChangeEvolog {
        id: change_id.to_owned(),
        entries,
        truncated,
    })
}

/// `jj file annotate`: which change introduced each line of one file as it
/// stands in `change_id`'s tree. The attribution walk (jj-lib's annotator)
/// runs over the whole visible graph, so every line resolves to a visible
/// commit — addressed like `GraphNode::id` so the pane can jump to it.
/// Refusals are curated for a GUI pane rather than CLI parity: binary and
/// oversized files have nothing line-shaped to attribute, and a conflicted
/// file is refused instead of annotating materialized conflict markers the
/// diff surface never shows (the CLI does the latter).
pub(super) fn build_file_annotation(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
    file_path: &str,
) -> Result<FileAnnotation, BackendError> {
    let commit = resolve_change_commit(repo, change_id)?;
    let repo_path = RepoPath::from_internal_string(file_path).map_err(|err| {
        BackendError::SnapshotFailed(format!("not a valid repository path: {err}"))
    })?;
    let tree = commit.tree();
    let value = pollster::block_on(tree.path_value(repo_path)).map_err(snapshot_err)?;
    let materialized = pollster::block_on(jj_lib::conflicts::materialize_tree_value(
        repo.store(),
        repo_path,
        value,
        tree.labels(),
    ))
    .map_err(snapshot_err)?;
    let mut file = match materialized {
        MaterializedTreeValue::File(file) => file,
        MaterializedTreeValue::Absent => {
            return Err(BackendError::SnapshotFailed(format!(
                "{file_path} does not exist in {change_id}"
            )))
        }
        MaterializedTreeValue::FileConflict(_) | MaterializedTreeValue::OtherConflict { .. } => {
            return Err(BackendError::SnapshotFailed(format!(
                "{file_path} is conflicted in {change_id}; conflict markers have no \
                 single origin — resolve the conflict before annotating"
            )))
        }
        _ => {
            return Err(BackendError::SnapshotFailed(format!(
                "{file_path} is not a regular file in {change_id}"
            )))
        }
    };
    let content = pollster::block_on(file.read_all(repo_path)).map_err(snapshot_err)?;
    if content.contains(&0) {
        return Err(BackendError::SnapshotFailed(format!(
            "{file_path} is binary; there are no lines to annotate"
        )));
    }
    if content.len() > MAX_DIFF_FILE_BYTES {
        return Err(BackendError::SnapshotFailed(format!(
            "{file_path} is too large to annotate"
        )));
    }

    let mut annotator = FileAnnotator::with_file_content(&commit, repo_path, content);
    let domain: Arc<ResolvedRevsetExpression> = RevsetExpression::visible_heads().ancestors();
    pollster::block_on(annotator.compute(repo.as_ref(), &domain)).map_err(snapshot_err)?;
    let annotation = annotator.to_annotation();

    let mut origin_index: HashMap<CommitId, u32> = HashMap::new();
    let mut origins: Vec<AnnotateOrigin> = Vec::new();
    let mut lines: Vec<AnnotateLine> = Vec::new();
    let mut truncated = false;
    for (origin, line) in annotation.line_origins() {
        if lines.len() >= MAX_ANNOTATE_LINES {
            truncated = true;
            break;
        }
        // Ok: introduced within the domain. Err: the walk stopped at this
        // commit — unreachable with the whole visible graph as the domain,
        // but attributing to the boundary commit is still the honest answer.
        let commit_id = match origin {
            Ok(origin) => origin.commit.id(),
            Err(origin) => origin.commit.id(),
        };
        let index = match origin_index.get(commit_id) {
            Some(index) => *index,
            None => {
                let origin_commit =
                    repo.store().get_commit(commit_id).map_err(snapshot_err)?;
                let index = origins.len() as u32;
                origins.push(AnnotateOrigin {
                    id: node_id(repo.as_ref(), &origin_commit),
                    change_id: short_change_id(repo.as_ref(), &origin_commit),
                    commit_id: short_commit_id(repo.as_ref(), origin_commit.id()),
                    summary: origin_commit
                        .description()
                        .lines()
                        .next()
                        .unwrap_or_default()
                        .trim()
                        .to_owned(),
                    author: author_display(&origin_commit),
                    timestamp: format_timestamp(&origin_commit.committer().timestamp),
                });
                origin_index.insert(commit_id.clone(), index);
                index
            }
        };
        // Like `content_lines`: the trailing newline is line shape, not
        // line content ('\r' stays, matching the diff surface).
        let raw: &[u8] = line.as_ref();
        let text = raw.strip_suffix(b"\n").unwrap_or(raw);
        lines.push(AnnotateLine {
            origin: index,
            text: String::from_utf8_lossy(text).into_owned(),
        });
    }
    Ok(FileAnnotation {
        id: change_id.to_owned(),
        path: file_path.to_owned(),
        origins,
        lines,
        truncated,
    })
}

/// The pickaxe (`jj log -S` semantics): walk visible history newest first
/// and report the changes where some file's occurrence count of `query`
/// differs between the two sides of the commit's parent diff — the changes
/// that introduced or removed the string, skipping ones that only moved it
/// within a file. A path containing the query also matches, so the same
/// walk answers "which change touched this file". Bounded three ways
/// (commits, hits, wall clock); the result reports how far it got.
pub(super) fn build_history_search(
    repo: &Arc<ReadonlyRepo>,
    query: &str,
) -> Result<HistorySearch, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let needle: Vec<u8> = query.trim().bytes().map(|b| b.to_ascii_lowercase()).collect();
    let mut result = HistorySearch {
        query: query.to_owned(),
        hits: Vec::new(),
        scanned: 0,
        truncated: false,
    };
    if needle.is_empty() {
        return Ok(result);
    }

    // Conflicted files materialize with markers, same as the diff surface,
    // so a search finds what the reader of that diff would see.
    let materialize_options = ConflictMaterializeOptions {
        marker_style: ConflictMarkerStyle::Diff,
        marker_len: None,
        merge: repo.store().merge_options().clone(),
    };

    let expr: Arc<ResolvedRevsetExpression> = RevsetExpression::visible_heads().ancestors();
    let revset = expr.evaluate(repo_ref).map_err(snapshot_err)?;
    let deadline = std::time::Instant::now() + SEARCH_TIME_BUDGET;
    for id in revset.iter_blocking() {
        if result.scanned as usize >= MAX_SEARCH_COMMITS
            || result.hits.len() >= MAX_SEARCH_HITS
            || std::time::Instant::now() >= deadline
        {
            // The iterator still had this commit to offer, so the walk is
            // reporting a prefix of history, not all of it.
            result.truncated = true;
            break;
        }
        let id = id.map_err(snapshot_err)?;
        let commit = repo.store().get_commit(&id).map_err(snapshot_err)?;
        result.scanned += 1;
        let (hit, timed_out) =
            search_commit(repo, &commit, &needle, &materialize_options, deadline)?;
        if let Some(hit) = hit {
            result.hits.push(hit);
        }
        if timed_out {
            result.truncated = true;
            break;
        }
    }
    Ok(result)
}

/// One commit's part of the pickaxe: diff it against its parent tree(s)
/// (copy-aware, so a pure rename pairs up and nets out) and count the
/// needle on both sides of every entry. Answers the hit (if any) plus
/// whether the deadline expired mid-commit — a giant commit must not hold
/// the whole search past its budget.
fn search_commit(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    needle: &[u8],
    materialize_options: &ConflictMaterializeOptions,
    deadline: std::time::Instant,
) -> Result<(Option<SearchHit>, bool), BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let parent_tree =
        pollster::block_on(commit.parent_tree(repo_ref.index())).map_err(snapshot_err)?;
    let tree = commit.tree();
    let copy_records = change_copy_records(repo, commit, None)?;
    let tree_diff = parent_tree.diff_with_copies(&tree, &EverythingMatcher, &copy_records);
    let labels = MergeDiff::new(parent_tree.labels(), tree.labels());
    let mut stream = std::pin::pin!(materialized_diff_stream(repo.store(), tree_diff, labels));

    let mut files: Vec<SearchFileHit> = Vec::new();
    let mut more_files = 0u32;
    let mut examined = 0usize;
    let mut timed_out = false;
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            if examined >= MAX_CHANGED_FILES || std::time::Instant::now() >= deadline {
                timed_out = std::time::Instant::now() >= deadline;
                break;
            }
            examined += 1;
            let values = entry.values.map_err(snapshot_err)?;
            let path = entry.path.target().as_internal_file_string().to_owned();
            let path_match = count_occurrences_ci(path.as_bytes(), needle) > 0;
            let left = pollster::block_on(git_diff_part(entry.path.target(), values.before, materialize_options))
                .map_err(snapshot_err)?;
            let right = pollster::block_on(git_diff_part(entry.path.target(), values.after, materialize_options))
                .map_err(snapshot_err)?;
            // Binary and oversized files count by path only — like the diff
            // surface, their contents are not text to search.
            let countable = |part: &GitDiffPart| {
                !part.content.is_binary && part.content.contents.len() <= MAX_DIFF_FILE_BYTES
            };
            let (added, removed) = if countable(&left) && countable(&right) {
                (
                    count_occurrences_ci(right.content.contents.as_ref(), needle),
                    count_occurrences_ci(left.content.contents.as_ref(), needle),
                )
            } else {
                (0, 0)
            };
            if path_match || added != removed {
                if files.len() < MAX_SEARCH_FILES {
                    files.push(SearchFileHit {
                        path,
                        added,
                        removed,
                        path_match,
                    });
                } else {
                    more_files += 1;
                }
            }
        }
        Ok::<_, BackendError>(())
    })?;
    if files.is_empty() {
        return Ok((None, timed_out));
    }
    let hit = SearchHit {
        id: node_id(repo_ref, commit),
        change_id: short_change_id(repo_ref, commit),
        commit_id: short_commit_id(repo_ref, commit.id()),
        description: commit.description().trim().to_owned(),
        author: author_display(commit),
        timestamp: format_timestamp(&commit.committer().timestamp),
        files,
        more_files,
    };
    Ok((Some(hit), timed_out))
}

/// Non-overlapping occurrences of `needle` in `haystack`, matched with
/// ASCII case folded (the needle arrives pre-lowercased). Non-ASCII bytes
/// compare exactly, so a UTF-8 needle still matches its literal bytes.
pub(super) fn count_occurrences_ci(haystack: &[u8], needle: &[u8]) -> u32 {
    if needle.is_empty() || haystack.len() < needle.len() {
        return 0;
    }
    let mut count = 0u32;
    let mut i = 0;
    while i + needle.len() <= haystack.len() {
        if haystack[i].to_ascii_lowercase() == needle[0]
            && haystack[i..i + needle.len()]
                .iter()
                .zip(needle)
                .all(|(h, n)| h.to_ascii_lowercase() == *n)
        {
            count += 1;
            i += needle.len();
        } else {
            i += 1;
        }
    }
    count
}
