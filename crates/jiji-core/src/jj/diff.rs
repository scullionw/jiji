//! Change details and file diffs, including conflicts inherited from a parent.

use super::*;
use base64::Engine as _;
use jj_lib::copies::CopiesTreeDiffEntryPath;

/// Status (and rename/copy source) for one entry of a copy-aware diff
/// stream. `before` is the source side for renames and copies, so absence
/// checks still classify adds and removes correctly.
fn entry_status(
    path: &CopiesTreeDiffEntryPath,
    before_absent: bool,
    after_absent: bool,
) -> (FileStatus, Option<String>) {
    if before_absent {
        return (FileStatus::Added, None);
    }
    if after_absent {
        return (FileStatus::Removed, None);
    }
    match &path.source {
        Some((source, operation)) => {
            let status = match operation {
                CopyOperation::Rename => FileStatus::Renamed,
                CopyOperation::Copy => FileStatus::Copied,
            };
            (status, Some(source.as_internal_file_string().to_owned()))
        }
        None => (FileStatus::Modified, None),
    }
}

pub(super) fn build_change_detail(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
) -> Result<ChangeDetail, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let commit = resolve_change_commit(repo, change_id)?;

    let parent_tree =
        pollster::block_on(commit.parent_tree(repo_ref.index())).map_err(snapshot_err)?;
    let tree = commit.tree();
    let copy_records = change_copy_records(repo, &commit, None)?;
    let mut stream = parent_tree.diff_with_copies(&tree, &EverythingMatcher, &copy_records);

    let mut files = Vec::new();
    let mut diffed_paths: Vec<RepoPathBuf> = Vec::new();
    let mut truncated = false;
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            if files.len() >= MAX_CHANGED_FILES {
                truncated = true;
                break;
            }
            let values = entry.values.map_err(snapshot_err)?;
            let (status, renamed_from) = entry_status(
                &entry.path,
                values.before.is_absent(),
                values.after.is_absent(),
            );
            diffed_paths.push(entry.path.target().to_owned());
            files.push(ChangedFile {
                path: entry.path.target().as_internal_file_string().to_owned(),
                status,
                renamed_from,
                has_conflict: !values.after.is_resolved(),
            });
        }
        Ok::<_, BackendError>(())
    })?;

    // Conflicted paths the parent-relative diff never mentions (inherited
    // or merge-created conflicts) still belong in the list — the same
    // appending `diff_trees` performs, so the file tree and the diff cards
    // agree on what a conflicted change shows.
    let diffed: HashSet<RepoPathBuf> = diffed_paths.iter().cloned().collect();
    let mut extra: Vec<(RepoPathBuf, ChangedFile)> = Vec::new();
    for (path, value) in blocking_iter(tree.conflicts()) {
        let value = value.map_err(snapshot_err)?;
        if diffed.contains(&path) || !file_only_conflict(&value) {
            continue;
        }
        if files.len() + extra.len() >= MAX_CHANGED_FILES {
            truncated = true;
            break;
        }
        let file = ChangedFile {
            path: path.as_internal_file_string().to_owned(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: true,
        };
        extra.push((path, file));
    }
    let files = merge_by_path(files, &diffed_paths, extra);
    if truncated {
        tracing::warn!(change_id, limit = MAX_CHANGED_FILES, "changed-file list truncated");
    }

    Ok(ChangeDetail {
        id: change_id.to_owned(),
        files,
        truncated,
    })
}

pub(super) fn build_change_diff(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
    mode: LineCompareMode,
) -> Result<ChangeDiff, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let commit = resolve_change_commit(repo, change_id)?;
    let parent_tree =
        pollster::block_on(commit.parent_tree(repo_ref.index())).map_err(snapshot_err)?;
    let copy_records = change_copy_records(repo, &commit, None)?;
    diff_trees(
        repo,
        change_id.to_owned(),
        None,
        parent_tree,
        commit.tree(),
        copy_records,
        mode,
    )
}

pub(super) enum Comparison {
    Trees,
    Edits,
    Workbench,
}

pub(super) fn build_compare_diff(
    repo: &Arc<ReadonlyRepo>,
    from_change_id: &str,
    to_change_id: &str,
    mode: LineCompareMode,
    comparison: Comparison,
) -> Result<ChangeDiff, BackendError> {
    let from = resolve_change_commit(repo, from_change_id)?;
    let to = resolve_change_commit(repo, to_change_id)?;
    let edits = match comparison {
        Comparison::Trees => false,
        Comparison::Edits => true,
        Comparison::Workbench => from.change_id() == to.change_id(),
    };
    let mut copy_records = CopyRecords::default();
    let before = if edits && from.parent_ids() != to.parent_ids() {
        // The old commit's copy records include changes to the base. They
        // do not describe this synthetic tree.
        pollster::block_on(rebase_to_dest_parent(repo.index(), &[from], &to))
            .map_err(snapshot_err)?
    } else {
        let stream = repo
            .store()
            .get_copy_records(None, from.id(), to.id())
            .map_err(snapshot_err)?;
        let records: Vec<_> = pollster::block_on(stream.collect());
        copy_records.add_records(
            records
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .map_err(snapshot_err)?,
        );
        from.tree()
    };
    diff_trees(
        repo,
        to_change_id.to_owned(),
        Some(from_change_id.to_owned()),
        before,
        to.tree(),
        copy_records,
        mode,
    )
}

/// Streams one tree-to-tree diff into renderable per-file content, under
/// the same file and line budgets regardless of which comparison asked.
fn diff_trees(
    repo: &Arc<ReadonlyRepo>,
    id: String,
    from: Option<String>,
    from_tree: jj_lib::merged_tree::MergedTree,
    to_tree: jj_lib::merged_tree::MergedTree,
    copy_records: CopyRecords,
    mode: LineCompareMode,
) -> Result<ChangeDiff, BackendError> {
    let tree_diff = from_tree.diff_with_copies(&to_tree, &EverythingMatcher, &copy_records);
    let labels = MergeDiff::new(from_tree.labels(), to_tree.labels());

    // Conflicted files materialize with jj's standard markers so the diff
    // shows what the CLI user would see in the working copy.
    let materialize_options = ConflictMaterializeOptions {
        marker_style: ConflictMarkerStyle::Diff,
        marker_len: None,
        merge: repo.store().merge_options().clone(),
    };

    let mut stream = std::pin::pin!(materialized_diff_stream(
        repo.store(),
        tree_diff,
        labels
    ));

    let mut files = Vec::new();
    let mut diffed_paths: Vec<RepoPathBuf> = Vec::new();
    let mut truncated = false;
    let mut budget = DiffBudget {
        lines: MAX_DIFF_TOTAL_LINES,
        images: MAX_IMAGE_TOTAL_BYTES,
        context: 4 << 20,
    };
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            if files.len() >= MAX_CHANGED_FILES {
                truncated = true;
                break;
            }
            let values = entry.values.map_err(snapshot_err)?;
            let (status, renamed_from) = entry_status(
                &entry.path,
                values.before.is_absent(),
                values.after.is_absent(),
            );
            let has_conflict = matches!(
                values.after,
                MaterializedTreeValue::FileConflict(_) | MaterializedTreeValue::OtherConflict { .. }
            );
            let path = entry.path.target();
            let content = if budget.lines == 0 {
                FileDiffContent::Omitted
            } else {
                file_diff_content(
                    path,
                    renamed_from.as_deref(),
                    values,
                    &materialize_options,
                    mode,
                    &mut budget,
                )?
            };
            diffed_paths.push(path.to_owned());
            files.push(FileDiff {
                path: path.as_internal_file_string().to_owned(),
                status,
                renamed_from,
                has_conflict,
                content,
            });
        }
        Ok::<_, BackendError>(())
    })?;

    // Conflicted paths the tree diff never mentions — a conflict inherited
    // from the parent, or a merge change whose auto-merge IS the conflict
    // (both trees hold the identical conflicted entry) — still need to be
    // seen: append them so opening a conflicted change always shows its
    // conflicts. Non-file conflicts (symlinks, deleted directories) stay
    // inbox-only, like the resolve verbs refuse them.
    let diffed: HashSet<RepoPathBuf> = diffed_paths.iter().cloned().collect();
    let mut extra: Vec<(RepoPathBuf, FileDiff)> = Vec::new();
    for (path, value) in blocking_iter(to_tree.conflicts()) {
        let value = value.map_err(snapshot_err)?;
        if diffed.contains(&path) || !file_only_conflict(&value) {
            continue;
        }
        if files.len() + extra.len() >= MAX_CHANGED_FILES {
            truncated = true;
            break;
        }
        let content = if budget.lines == 0 {
            FileDiffContent::Omitted
        } else {
            let Some(file) = pollster::block_on(try_materialize_file_conflict_value(
                repo.store(),
                &path,
                &value,
                to_tree.labels(),
            ))
            .map_err(snapshot_err)?
            else {
                continue;
            };
            conflict_diff_content(&file, &materialize_options, &mut budget)
                .unwrap_or_else(|| unrenderable_conflict_content(&file))
        };
        let file = FileDiff {
            path: path.as_internal_file_string().to_owned(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: true,
            content,
        };
        extra.push((path, file));
    }
    let files = merge_by_path(files, &diffed_paths, extra);
    if truncated {
        tracing::warn!(change_id = id, limit = MAX_CHANGED_FILES, "diff file list truncated");
    }

    Ok(ChangeDiff {
        id,
        from,
        files,
        truncated,
    })
}

/// MIME type for paths whose extension marks an image the diff shows
/// inline; None for everything else.
fn image_mime(path: &str) -> Option<&'static str> {
    let ext = std::path::Path::new(path).extension()?.to_str()?;
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        "bmp" => Some("image/bmp"),
        "ico" => Some("image/x-icon"),
        "avif" => Some("image/avif"),
        "tif" | "tiff" => Some("image/tiff"),
        "heic" => Some("image/heic"),
        _ => None,
    }
}

/// One side of an image comparison: metadata always, bytes inlined while
/// they fit the per-side cap and the change-wide budget. None for an
/// absent side (added/removed file).
fn image_side(part: &GitDiffPart, mime: &str, image_budget: &mut usize) -> Option<ImageContent> {
    part.mode?;
    let bytes: &[u8] = part.content.contents.as_ref();
    let inline = bytes.len() <= MAX_IMAGE_INLINE_BYTES && bytes.len() <= *image_budget;
    if inline {
        *image_budget -= bytes.len();
    }
    Some(ImageContent {
        mime: mime.to_owned(),
        size: bytes.len() as u64,
        data: inline.then(|| base64::engine::general_purpose::STANDARD.encode(bytes)),
    })
}

/// Bound cached hidden text separately from rendered lines. A large
/// change can exhaust this without costing later files their visible hunks.
struct DiffBudget {
    lines: usize,
    images: usize,
    context: usize,
}

impl DiffBudget {
    fn keep(&mut self, text: String) -> String {
        if text.len() > self.context {
            return String::new();
        }
        self.context -= text.len();
        text
    }
}

/// Diff one file's materialized sides into renderable content, charging
/// emitted lines against the change-wide budget.
fn file_diff_content(
    path: &RepoPath,
    renamed_from: Option<&str>,
    values: MergeDiff<MaterializedTreeValue>,
    options: &ConflictMaterializeOptions,
    mode: LineCompareMode,
    budget: &mut DiffBudget,
) -> Result<FileDiffContent, BackendError> {
    // A conflicted new side renders as its merge structure so the resolve
    // verbs' choice is informed; binary or oversized conflicts keep the
    // marker-text pipeline below, like any other content.
    if let MaterializedTreeValue::FileConflict(conflict) = &values.after {
        if let Some(content) = conflict_diff_content(conflict, options, budget) {
            return Ok(content);
        }
    }
    let left = pollster::block_on(git_diff_part(path, values.before, options)).map_err(snapshot_err)?;
    let right = pollster::block_on(git_diff_part(path, values.after, options)).map_err(snapshot_err)?;
    if left.content.is_binary || right.content.is_binary {
        // Compare as pictures when every present side sits at an image
        // path. Gated on binary content so image-named text (an LFS
        // pointer, say) still diffs as the text it is; each side's MIME
        // follows its own path, so a rename across formats keeps both
        // previews honest.
        let old_mime = image_mime(renamed_from.unwrap_or(path.as_internal_file_string()));
        let new_mime = image_mime(path.as_internal_file_string());
        let old_ok = left.mode.is_none() || old_mime.is_some();
        let new_ok = right.mode.is_none() || new_mime.is_some();
        if old_ok && new_ok {
            return Ok(FileDiffContent::Image {
                old: old_mime.and_then(|mime| image_side(&left, mime, &mut budget.images)),
                new: new_mime.and_then(|mime| image_side(&right, mime, &mut budget.images)),
            });
        }
        return Ok(FileDiffContent::Binary {
            old_size: left.mode.map(|_| left.content.contents.len() as u64),
            new_size: right.mode.map(|_| right.content.contents.len() as u64),
        });
    }
    if left.content.contents.len() > MAX_DIFF_FILE_BYTES
        || right.content.contents.len() > MAX_DIFF_FILE_BYTES
    {
        return Ok(FileDiffContent::TooLarge);
    }

    let raw_hunks = line_hunks(&left.content.contents, &right.content.contents, mode);

    // Hunk labels come from the side that still has content: the new
    // side, except for deletions.
    let family = crate::funcname::FuncFamily::of(path.as_internal_file_string());
    let label_old_side =
        right.content.contents.is_empty() && !left.content.contents.is_empty();
    let label_lines: Vec<&[u8]> = if family.is_some() {
        let side: &[u8] = if label_old_side {
            left.content.contents.as_ref()
        } else {
            right.content.contents.as_ref()
        };
        side.split(|&b| b == b'\n').collect()
    } else {
        Vec::new()
    };

    let mut hunks = Vec::new();
    let mut hunks_truncated = false;
    let mut previous_start = 0;
    let mut context = None;
    for hunk in &raw_hunks {
        if budget.lines == 0 {
            hunks_truncated = true;
            break;
        }
        // A single hunk can dwarf the remaining budget (one giant rewrite);
        // trim its tail rather than letting it overshoot the change-wide
        // cap by thousands of lines. Numbering survives a tail trim.
        let take = budget.lines.min(hunk.lines.len());
        if take < hunk.lines.len() {
            hunks_truncated = true;
        }
        budget.lines -= take;
        if let Some(family) = family {
            let start = if label_old_side {
                hunk.left_line_range.start
            } else {
                hunk.right_line_range.start
            };
            // Hunk starts are ordered on either side. If there is no new
            // declaration between them, the previous hunk's label still applies.
            if let Some(label) = crate::funcname::enclosing_symbol(
                &label_lines[previous_start..],
                start - previous_start,
                family,
            ) {
                context = Some(label);
            }
            previous_start = start;
        }
        let lines: Vec<_> = hunk
            .lines
            .iter()
            .take(take)
            .map(|&(kind, bytes)| (kind, line_text(bytes)))
            .collect();
        hunks.push(DiffHunk {
            old_start: hunk.left_line_range.start as u32 + 1,
            new_start: hunk.right_line_range.start as u32 + 1,
            context: context.clone(),
            lines: crate::intraline::refine_lines(&lines),
        });
    }
    let mut gaps = Vec::new();
    if !hunks_truncated && !hunks.is_empty() && budget.context > 0 {
        let mut lines = right.content.contents.split_inclusive(|b| *b == b'\n');
        let mut cursor = 0;
        for hunk in &raw_hunks {
            let range = &hunk.right_line_range;
            let hidden = lines.by_ref().take(range.start - cursor);
            gaps.push(budget.keep(hidden.map(String::from_utf8_lossy).collect()));
            if !range.is_empty() {
                lines.nth(range.len() - 1);
            }
            cursor = range.end;
        }
        gaps.push(budget.keep(lines.map(String::from_utf8_lossy).collect()));
        if gaps.iter().all(String::is_empty) {
            gaps.clear();
        }
    }
    Ok(FileDiffContent::Text {
        gaps,
        hunks,
        truncated: hunks_truncated,
    })
}

/// One conflicted file value as its merge structure: resolved runs
/// interleaved with conflict regions, every side of a region shown as its
/// diff from the merge base — jj's diff-style marker semantics made
/// structural. None when the structure cannot speak for the file (a
/// binary or oversized side, or contents that merge cleanly — an
/// executable-bit-only conflict); those keep the marker-text pipeline.
fn conflict_diff_content(
    file: &MaterializedFileConflictValue,
    options: &ConflictMaterializeOptions,
    budget: &mut DiffBudget,
) -> Option<FileDiffContent> {
    if file
        .contents
        .iter()
        .any(|side| side.len() > MAX_DIFF_FILE_BYTES || side.contains(&0u8))
    {
        return None;
    }
    let jj_lib::files::MergeResult::Conflict(hunks) =
        jj_lib::files::merge_hunks(&file.contents, &options.merge)
    else {
        return None;
    };

    let mut sections = Vec::new();
    let mut truncated = false;
    for (index, hunk) in hunks.iter().enumerate() {
        if let Some(content) = hunk.as_resolved() {
            let head = if index == 0 { 0 } else { DIFF_CONTEXT_LINES };
            let tail = if index + 1 == hunks.len() {
                0
            } else {
                DIFF_CONTEXT_LINES
            };
            let mut lines = content.split_inclusive(|b| *b == b'\n');
            let count = lines.clone().count();
            let skip = count.saturating_sub(head + tail);
            let Some(remaining) = budget.lines.checked_sub(count - skip) else {
                truncated = true;
                break;
            };
            budget.lines = remaining;
            let context = |bytes: &[u8]| DiffLine::plain(DiffLineKind::Context, line_text(bytes));
            // Build rows only for the flanks facing a conflict. The middle
            // stays a single string until the reader asks to see it.
            if skip > 0 {
                if head > 0 {
                    sections.push(ConflictSection::Resolved {
                        lines: lines.by_ref().take(head).map(context).collect(),
                    });
                }
                let hidden = lines.by_ref().take(skip);
                sections.push(ConflictSection::Elided {
                    lines: skip as u32,
                    text: budget.keep(hidden.map(String::from_utf8_lossy).collect()),
                });
            }
            let lines: Vec<_> = lines.map(context).collect();
            if !lines.is_empty() {
                sections.push(ConflictSection::Resolved { lines });
            }
        } else {
            // As in jj's markers, side i pairs with base i while bases
            // last. A two-sided region compares both against the same base.
            let bases: Vec<_> = hunk.removes().collect();
            // Show a region only if every side fits. Charge the budget
            // once we know the region will actually be rendered.
            let mut remaining = budget.lines;
            let sides = hunk
                .adds()
                .enumerate()
                .map(|(index, side)| {
                    let base = bases[index.min(bases.len() - 1)];
                    Some(ConflictSideDiff {
                        label: file.labels.get_add(index).map(str::to_owned),
                        lines: conflict_side(base, side, &mut remaining)?,
                    })
                })
                .collect::<Option<_>>();
            let Some(sides) = sides else {
                truncated = true;
                break;
            };
            budget.lines = remaining;
            sections.push(ConflictSection::Region { sides });
        }
    }
    Some(FileDiffContent::Conflict {
        revision: (!truncated)
            .then(|| conflicts::revision(file, &options.merge))
            .flatten(),
        sections,
        truncated,
    })
}

fn conflict_side(base: &[u8], side: &[u8], remaining: &mut usize) -> Option<Vec<DiffLine>> {
    let mut lines = Vec::new();
    let mut append = |kind, bytes: &[u8]| {
        for line in bytes.split_inclusive(|b| *b == b'\n') {
            *remaining = remaining.checked_sub(1)?;
            lines.push((kind, line_text(line)));
        }
        Some(())
    };
    for part in ContentDiff::by_line([base, side]).hunks() {
        if part.kind == DiffHunkKind::Matching {
            append(DiffLineKind::Context, part.contents[0])?;
        } else {
            append(DiffLineKind::Removed, part.contents[0])?;
            append(DiffLineKind::Added, part.contents[1])?;
        }
    }
    Some(crate::intraline::refine_lines(&lines))
}

fn line_text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes.strip_suffix(b"\n").unwrap_or(bytes)).into_owned()
}

/// True when every term of a conflicted tree value is a normal file (or
/// absent) — the conflicts the diff surface can render and the resolve
/// verbs can act on. Symlink and tree conflicts stay inbox-only.
fn file_only_conflict(value: &MergedTreeValue) -> bool {
    value
        .iter()
        .all(|term| matches!(term, None | Some(TreeValue::File { .. })))
}

/// Content for an appended conflicted file the structural renderer cannot
/// speak for. Both trees hold the identical entry (that is why the diff
/// stream skipped it), so there is no old/new story to tell: an oversized
/// side reports itself, a binary side compares as nothing but bytes, and
/// contents that merge cleanly (an executable-bit-only conflict) are a
/// contentless change.
fn unrenderable_conflict_content(file: &MaterializedFileConflictValue) -> FileDiffContent {
    if file.contents.iter().any(|side| side.len() > MAX_DIFF_FILE_BYTES) {
        return FileDiffContent::TooLarge;
    }
    if file.contents.iter().any(|side| side.contains(&0u8)) {
        return FileDiffContent::Binary {
            old_size: None,
            new_size: None,
        };
    }
    FileDiffContent::Text {
        gaps: vec![],
        hunks: Vec::new(),
        truncated: false,
    }
}

/// Merges path-ordered appended entries into a path-ordered list.
/// `item_paths` are the existing items' repo paths, index-aligned.
fn merge_by_path<T>(
    items: Vec<T>,
    item_paths: &[RepoPathBuf],
    extra: Vec<(RepoPathBuf, T)>,
) -> Vec<T> {
    if extra.is_empty() {
        return items;
    }
    let mut merged = Vec::with_capacity(items.len() + extra.len());
    let mut extra_iter = extra.into_iter().peekable();
    for (path, item) in item_paths.iter().zip(items) {
        while extra_iter.peek().is_some_and(|(p, _)| p < path) {
            merged.push(extra_iter.next().unwrap().1);
        }
        merged.push(item);
    }
    merged.extend(extra_iter.map(|(_, item)| item));
    merged
}
