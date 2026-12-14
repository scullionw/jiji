//! The display and the split/discard verifier must agree on every line.
//! jj's unified formatter also word-diffs entire chunks. We only need
//! lines here, since the display refines its paired lines separately.

use super::*;
use jj_lib::copies::CopiesTreeDiffEntry;
use jj_lib::diff_presentation::diff_by_line;
use std::ops::Range;

pub(super) mod sparse;

#[derive(Default)]
pub(super) struct LineHunk<'a> {
    pub left_line_range: Range<usize>,
    pub right_line_range: Range<usize>,
    pub lines: Vec<(DiffLineKind, &'a [u8])>,
}

impl<'a> LineHunk<'a> {
    fn extend(
        &mut self,
        kind: DiffLineKind,
        lines: impl Iterator<Item = &'a [u8]>,
        remaining: &mut usize,
    ) {
        let start = self.lines.len();
        self.lines
            .extend(lines.take(*remaining).map(|line| (kind, line)));
        let n = self.lines.len() - start;
        *remaining -= n;
        if kind != DiffLineKind::Added {
            self.left_line_range.end += n;
        }
        if kind != DiffLineKind::Removed {
            self.right_line_range.end += n;
        }
    }
}

pub(super) fn line_hunks<'a>(
    old: &'a [u8],
    new: &'a [u8],
    mode: LineCompareMode,
) -> Vec<LineHunk<'a>> {
    limited_line_hunks(old, new, mode, usize::MAX)
}

/// Keep the split verifier unbounded within its file limit. Preview and
/// review only need their line budget plus one line to detect truncation.
/// A byte budget alone still allows millions of short lines.
pub(super) fn limited_line_hunks<'a>(
    old: &'a [u8],
    new: &'a [u8],
    mode: LineCompareMode,
    limit: usize,
) -> Vec<LineHunk<'a>> {
    if let Some(edit) = sparse::at_most_one(old, new, mode) {
        return from_ranges(old, new, edit.ranges(), limit);
    }
    let diff = diff_by_line([old, new], &mode);
    from_ranges(old, new, diff.hunk_ranges(), limit)
}

/// Consume whole lines without storing their offsets. This includes the
/// newline on the last line taken, if there is one.
pub(super) fn take_lines<'a>(text: &mut &'a [u8], count: usize) -> &'a [u8] {
    if count == 0 {
        return &[];
    }
    let end = memchr::memchr_iter(b'\n', text)
        .nth(count - 1)
        .map_or(text.len(), |pos| pos + 1);
    let (lines, tail) = text.split_at(end);
    *text = tail;
    lines
}

pub(super) fn count_lines(bytes: &[u8]) -> usize {
    memchr::memchr_iter(b'\n', bytes).count()
        + usize::from(bytes.last().is_some_and(|&b| b != b'\n'))
}

/// Layout from jj's byte ranges. A background scan of the same pair can
/// supply the ranges when a reader asks for an expanded preview.
pub(super) fn from_ranges<'a>(
    old: &'a [u8],
    new: &'a [u8],
    ranges: impl Iterator<Item = jj_lib::diff::DiffHunkRange>,
    mut remaining: usize,
) -> Vec<LineHunk<'a>> {
    use DiffLineKind::*;
    let mut hunks = Vec::new();
    let mut current = LineHunk::default();
    let mut parts = ranges.peekable();
    let newline = |b: &u8| *b == b'\n';
    while let Some(part) = parts.next() {
        if remaining == 0 {
            break;
        }
        if part.kind == DiffHunkKind::Different {
            current.extend(
                Removed,
                old[part.ranges[0].clone()].split_inclusive(newline),
                &mut remaining,
            );
            current.extend(
                Added,
                new[part.ranges[1].clone()].split_inclusive(newline),
                &mut remaining,
            );
            continue;
        }
        let mut text = &new[part.ranges[1].clone()];
        if !current.lines.is_empty() {
            let context = take_lines(&mut text, DIFF_CONTEXT_LINES);
            current.extend(Context, context.split_inclusive(newline), &mut remaining);
        }
        let lines = count_lines(text);
        let keep = if parts.peek().is_some() {
            DIFF_CONTEXT_LINES
        } else {
            0
        };
        let skip = lines.saturating_sub(keep);
        if skip > 0 {
            if keep == 0 {
                text = &[];
            } else {
                take_lines(&mut text, skip);
            }
            let left = current.left_line_range.end + skip;
            let right = current.right_line_range.end + skip;
            if !current.lines.is_empty() {
                hunks.push(current);
            }
            current = LineHunk {
                left_line_range: left..left,
                right_line_range: right..right,
                lines: Vec::new(),
            };
        }
        current.extend(Context, text.split_inclusive(newline), &mut remaining);
    }
    if !current.lines.is_empty() {
        hunks.push(current);
    }
    hunks
}

/// How a `SplitSelection` partitions one change's diff, plus the tree the
/// selected side builds. Shared by `split_change` (the selection becomes
/// the carved-off half) and `squash_into` (the selection moves into
/// another change).
pub(super) struct SelectedChanges {
    /// The parent tree with the selected content applied: whole selected
    /// files restored from the change's tree, then the chosen hunks of
    /// partially selected files spliced in.
    pub(super) tree: MergedTree,
    pub(super) parent_tree: MergedTree,
    /// Files selected whole.
    pub(super) whole_files: usize,
    /// Files with a subset of their hunks selected.
    pub(super) partial_files: usize,
}

/// Builds the selected side of a file/hunk selection over one change's
/// diff. Whole files are the `restore_tree` fast path; a hunk entry
/// rebuilds its file as the parent side's content with just the chosen
/// hunks applied, where the hunks are re-derived from the trees here and
/// matched against the coordinates the panel rendered — a mismatch means
/// the change moved since then, and rewriting it anyway could carve
/// content the user never saw. Selections that change nothing are refused.
pub(super) fn select_changes(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    change_id: &str,
    selection: &[SplitSelection],
) -> Result<SelectedChanges, BackendError> {
    selection_side(repo, commit, change_id, selection, true)
}

/// The other side of a parallel split must start from the original
/// parent, too. Splice the complementary lines directly. Subtracting a
/// patch by tree merge can create a conflict between adjacent edits.
pub(super) fn selection_side(
    repo: &Arc<ReadonlyRepo>,
    commit: &Commit,
    change_id: &str,
    selection: &[SplitSelection],
    selected: bool,
) -> Result<SelectedChanges, BackendError> {
    // Partition the selection: whole files stay the restore_tree fast
    // path; hunk entries rebuild their file's content below.
    let mut paths = Vec::with_capacity(selection.len());
    let mut partial = HashMap::new();
    for entry in selection {
        let repo_path = RepoPathBuf::from_internal_string(entry.path.as_str()).map_err(|err| {
            BackendError::MutationFailed(format!("not a valid repository path: {err}"))
        })?;
        match entry.hunks.as_deref() {
            None => {}
            Some([]) => {
                return Err(BackendError::MutationFailed(format!(
                    "no hunks selected in {}",
                    entry.path
                )));
            }
            Some(hunks) => {
                partial.entry(repo_path.clone()).or_insert(hunks);
            }
        }
        paths.push(repo_path);
    }
    let commit_tree = commit.tree();
    let parent_tree = pollster::block_on(commit.parent_tree(repo.index())).map_err(snapshot_err)?;
    let copies = change_copy_records(repo, commit, Some(&paths))?;
    let matcher = FilesMatcher::new(paths);
    let mut stream = parent_tree.diff_with_copies(&commit_tree, &matcher, &copies);
    let mut whole_paths = Vec::new();
    let mut whole_files = 0;
    let mut partial_overrides: Vec<(RepoPathBuf, TreeValue)> = Vec::new();
    pollster::block_on(async {
        while let Some(entry) = stream.next().await {
            // Selecting a rename moves the path along with the picked
            // contents. A copy leaves its independently editable source alone.
            if let Some((source, CopyOperation::Rename)) = &entry.path.source {
                whole_paths.push(source.clone());
            }
            let target = entry.path.target.clone();
            let Some(wanted) = partial.remove(&target) else {
                entry.values.map_err(snapshot_err)?;
                whole_paths.push(target);
                whole_files += 1;
                continue;
            };
            let mut target = target;
            if !selected {
                // Restore both paths of a rename. Only the checked half
                // renames the file, so the other edits stay at the old path.
                whole_paths.push(target.clone());
                if let Some((source, CopyOperation::Rename)) = &entry.path.source {
                    target = source.clone();
                }
            }
            // Selecting all lines of a deletion must remove the path.
            // For an existing file a mode flip still belongs to the
            // remainder even when all the changed lines were selected.
            let whole_if_all = entry.values.as_ref().is_ok_and(|v| {
                v.after.is_absent()
                    || (!selected
                        && (v.before.is_absent()
                            || matches!(&entry.path.source, Some((_, CopyOperation::Copy)))))
            });
            let (splice, executable, copy_id) =
                splice_file(&parent_tree, &commit_tree, entry, wanted, selected).await?;
            if whole_if_all && splice.all {
                if selected {
                    whole_paths.push(target);
                }
                whole_files += 1;
                continue;
            }
            let id = repo
                .store()
                .write_file(&target, &mut splice.content.as_slice())
                .await
                .map_err(mutation_err)?;
            partial_overrides.push((
                target,
                TreeValue::File {
                    id,
                    executable,
                    copy_id,
                },
            ));
        }
        Ok::<_, BackendError>(())
    })?;
    if let Some(path) = partial.keys().next() {
        return Err(BackendError::MutationFailed(format!(
            "{} does not change anything in {change_id}",
            path.as_internal_file_string()
        )));
    }
    let partial_files = partial_overrides.len();
    if whole_files == 0 && partial_files == 0 {
        return Err(BackendError::MutationFailed(format!(
            "none of the selected files change anything in {change_id}"
        )));
    }

    // The selected side's tree: the parent tree with the whole selected
    // paths restored from the change's tree, then the hunk-selected
    // files' rebuilt content layered on top.
    let selected_paths = FilesMatcher::new(
        whole_paths
            .iter()
            .chain(partial_overrides.iter().map(|(target, _)| target)),
    );
    let original = (&commit_tree, format!("commit {}", commit.id().hex()));
    let parents = (&parent_tree, "parents".to_owned());
    let (from, onto) = if selected {
        (original, parents)
    } else {
        (parents, original)
    };
    let selected_tree = pollster::block_on(restore_tree(
        from.0,
        onto.0,
        from.1,
        onto.1,
        &FilesMatcher::new(whole_paths),
    ))
    .map_err(mutation_err)?;
    let selected_tree = if partial_overrides.is_empty() {
        selected_tree
    } else {
        let mut builder = MergedTreeBuilder::new(selected_tree);
        for (file_path, value) in partial_overrides {
            builder.set_or_remove(file_path, Some(value));
        }
        pollster::block_on(builder.write_tree()).map_err(mutation_err)?
    };
    check_unselected_paths(onto.0, &selected_tree, &selected_paths)?;
    Ok(SelectedChanges {
        tree: selected_tree,
        parent_tree,
        whole_files,
        partial_files,
    })
}

/// A file/directory collision can turn an unchecked sibling into part of a
/// tree conflict. Refuse before committing or checking out such a selection.
pub(super) fn check_unselected_paths(
    before: &MergedTree,
    after: &MergedTree,
    selected: &FilesMatcher,
) -> Result<(), BackendError> {
    let others = DifferenceMatcher::new(EverythingMatcher, selected);
    let mut diff = before.diff(after, &others);
    if let Some(entry) = pollster::block_on(diff.next()) {
        entry.values.map_err(snapshot_err)?;
        return Err(BackendError::MutationFailed(format!(
            "applying this selection would also change {}",
            entry.path.as_internal_file_string()
        )));
    }
    Ok(())
}

/// One hunk-selected file rebuilt from its freshly derived diff: the
/// parent side's content with a verified subset of the hunks applied.
pub(super) struct HunkSplice {
    pub(super) content: Vec<u8>,
    /// The wanted set covered every change the diff has — every hunk
    /// selected whole, or with line picks naming all its changed lines.
    pub(super) all: bool,
}

/// What one freshly derived hunk contributes to the splice. For a partial
/// hunk the mask is indexed by its rendered lines.
#[derive(Clone)]
enum HunkPick {
    Unselected,
    Whole,
    Lines(Vec<bool>),
}

/// Derives `before → after`'s unified hunks exactly as the diff surface
/// rendered them, matches `wanted` against their coordinates, and splices
/// a subset onto the parent side's content: the wanted hunks — or just
/// their picked lines — themselves (`keep_wanted`; a split carves them
/// out) or their complement (a hunk restore discards them). A coordinate
/// or line pick that no longer matches means the change moved underneath
/// the surface — refused, because rewriting anyway could touch content
/// the user never saw. Binary and oversized files are refused too: their
/// hunks were never rendered, so there are no coordinates to trust.
pub(super) fn splice_hunks(
    before_content: &[u8],
    after_content: &[u8],
    wanted: &[SplitHunk],
    display: &str,
    keep_wanted: bool,
) -> Result<HunkSplice, BackendError> {
    if before_content.contains(&0) || after_content.contains(&0) {
        return Err(BackendError::MutationFailed(format!(
            "{display} is binary; hunks cannot be selected — \
             check the whole file instead"
        )));
    }
    if before_content.len() > MAX_DIFF_FILE_BYTES || after_content.len() > MAX_DIFF_FILE_BYTES {
        return Err(BackendError::MutationFailed(format!(
            "{display} is too large to split by hunk — \
             check the whole file instead"
        )));
    }
    let raw_hunks = line_hunks(before_content, after_content, LineCompareMode::Exact);
    let mut chosen = vec![HunkPick::Unselected; raw_hunks.len()];
    for want in wanted {
        let starts = (want.old_start as usize, want.new_start as usize);
        // Unified hunks are in file order, regardless of the order of the picks.
        let found = raw_hunks
            .binary_search_by_key(&starts, |hunk| {
                (
                    hunk.left_line_range.start + 1,
                    hunk.right_line_range.start + 1,
                )
            })
            .ok()
            .filter(|&index| {
                let hunk = &raw_hunks[index];
                hunk.left_line_range.len() == want.old_lines as usize
                    && hunk.right_line_range.len() == want.new_lines as usize
            });
        let Some(found) = found else {
            return Err(BackendError::MutationFailed(format!(
                "the diff of {display} no longer matches the selected \
                 hunks — the change moved; refresh and try again"
            )));
        };
        chosen[found] = match want.lines.as_deref() {
            None => HunkPick::Whole,
            Some([]) => {
                return Err(BackendError::MutationFailed(format!(
                    "no lines selected in a hunk of {display}"
                )));
            }
            Some(picks) => {
                let mut picked = vec![false; raw_hunks[found].lines.len()];
                for &pick in picks {
                    match raw_hunks[found].lines.get(pick as usize) {
                        None => {
                            return Err(BackendError::MutationFailed(format!(
                                "the diff of {display} no longer matches the selected \
                                 hunks — the change moved; refresh and try again"
                            )));
                        }
                        Some((DiffLineKind::Context, _)) => {
                            return Err(BackendError::MutationFailed(format!(
                                "a context line of {display} was selected — only \
                                 added or removed lines carry a change to pick"
                            )));
                        }
                        Some(_) => picked[pick as usize] = true,
                    }
                }
                HunkPick::Lines(picked)
            }
        };
    }
    let all = chosen
        .iter()
        .zip(&raw_hunks)
        .all(|(pick, hunk)| match pick {
            HunkPick::Unselected => false,
            HunkPick::Whole => true,
            HunkPick::Lines(picked) => {
                hunk.lines
                    .iter()
                    .enumerate()
                    .all(|(index, (line_type, _))| {
                        matches!(line_type, DiffLineKind::Context) || picked[index]
                    })
            }
        });
    // Splice the kept hunks into the parent content. Left lines split
    // \n-inclusive, matching the diff's own line ranges, so unchanged
    // stretches (including skipped hunks) copy through byte-exact.
    let left_lines: Vec<&[u8]> = before_content.split_inclusive(|b| *b == b'\n').collect();
    let mut content: Vec<u8> = Vec::with_capacity(after_content.len());
    let mut cursor = 0usize;
    for (hunk, pick) in raw_hunks.iter().zip(&chosen) {
        // Whether any of this hunk's changes make it into the output;
        // hunks contributing nothing copy through the cursor path.
        let enters = match pick {
            HunkPick::Unselected => !keep_wanted,
            HunkPick::Whole => keep_wanted,
            HunkPick::Lines(_) => true,
        };
        if !enters {
            continue;
        }
        for line in &left_lines[cursor..hunk.left_line_range.start] {
            content.extend_from_slice(line);
        }
        for (index, (line_type, bytes)) in hunk.lines.iter().enumerate() {
            // A picked line's change applies on the `keep_wanted` side and
            // stays behind on the other; unpicked lines the reverse. An
            // applied removal drops the old line, an applied addition
            // emits the new one; context always copies through.
            let applies = match pick {
                HunkPick::Unselected => !keep_wanted,
                HunkPick::Whole => keep_wanted,
                HunkPick::Lines(picked) => picked[index] == keep_wanted,
            };
            let emit = match line_type {
                DiffLineKind::Context => true,
                DiffLineKind::Removed => !applies,
                DiffLineKind::Added => applies,
            };
            if emit {
                content.extend_from_slice(bytes);
            }
        }
        cursor = hunk.left_line_range.end;
    }
    for line in &left_lines[cursor..] {
        content.extend_from_slice(line);
    }
    Ok(HunkSplice { content, all })
}

/// How selections read in outcome summaries: "2 files", "parts of 1 file",
/// "1 file and parts of 2 more".
pub(crate) fn files_phrase(whole: usize, partial: usize) -> String {
    match (whole, partial) {
        (w, 0) => format!("{w} file{}", if w == 1 { "" } else { "s" }),
        (0, p) => format!("parts of {p} file{}", if p == 1 { "" } else { "s" }),
        (w, p) => format!("{w} file{} and parts of {p} more", if w == 1 { "" } else { "s" }),
    }
}

/// Rebuild a file from the same source and target that supplied the visible
/// hunks. A split retains the parent's mode, a discard retains the change's.
pub(super) async fn splice_file(
    parent_tree: &MergedTree,
    commit_tree: &MergedTree,
    entry: CopiesTreeDiffEntry,
    wanted: &[SplitHunk],
    keep_wanted: bool,
) -> Result<(HunkSplice, bool, CopyId), BackendError> {
    let values = entry.values.map_err(snapshot_err)?;
    let (before, old) = split_file_side(parent_tree, entry.path.source(), values.before).await?;
    let (after, new) = split_file_side(commit_tree, entry.path.target(), values.after).await?;
    let display = entry.path.target.as_internal_file_string();
    let splice = splice_hunks(&old, &new, wanted, display, keep_wanted)?;
    let mode = if keep_wanted {
        before.or(after)
    } else {
        after.or(before)
    };
    let (executable, copy_id) = mode.ok_or_else(|| {
        BackendError::MutationFailed(format!("{display} does not change anything in this change"))
    })?;
    Ok((splice, executable, copy_id))
}

pub(super) async fn split_file_side(
    tree: &MergedTree,
    path: &RepoPath,
    value: MergedTreeValue,
) -> Result<(Option<(bool, CopyId)>, Vec<u8>), BackendError> {
    use futures::io::AsyncReadExt as _;
    match value.into_resolved() {
        Ok(None) => Ok((None, Vec::new())),
        Ok(Some(TreeValue::File {
            id,
            executable,
            copy_id,
        })) => {
            let reader = tree
                .store()
                .read_file(path, &id)
                .await
                .map_err(snapshot_err)?;
            let mut content = Vec::new();
            reader
                .take(MAX_DIFF_FILE_BYTES as u64 + 1)
                .read_to_end(&mut content)
                .await
                .map_err(snapshot_err)?;
            Ok((Some((executable, copy_id)), content))
        }
        _ => Err(BackendError::MutationFailed(format!(
            "{} is not a regular file here (or is conflicted); hunks cannot \
             be selected — check the whole file instead",
            path.as_internal_file_string()
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jj_lib::diff_presentation::unified::{unified_diff_hunks, DiffLineType};

    #[test]
    fn consuming_lines_preserves_every_byte_and_the_unterminated_tail() {
        for text in ["", "\n", "\n\nx", "\r\n", "a\nb\n", "é\r\n🍎\n\n雪"] {
            for n in 0..=8 {
                let mut tail = text.as_bytes();
                let got = take_lines(&mut tail, n);
                let expected: String = text.split_inclusive('\n').take(n).collect();
                assert_eq!(got, expected.as_bytes());
                assert_eq!(tail, &text.as_bytes()[expected.len()..]);
            }
        }
    }

    #[test]
    fn previews_only_materialize_the_requested_prefix_of_a_huge_hunk() {
        let blank = vec![b'\n'; 4 << 20];
        for (a, b) in [(&blank[..], &[][..]), (&[][..], &blank[..])] {
            let page = limited_line_hunks(a, b, LineCompareMode::Exact, 21);
            assert_eq!(page.len(), 1);
            assert_eq!(page[0].lines.len(), 21);
            assert!(page[0].lines.capacity() < 64);
        }
    }

    #[test]
    fn hunks_match_jj_at_context_boundaries_and_eof() {
        for n in 0..=10 {
            let gap = "same\r\n".repeat(n);
            let old = format!("{gap}delete\nfirst\n{gap}old\n{gap}");
            let new = format!("{gap}first\n{gap}fresh\nlast{gap}");
            for (a, b) in [
                ("", new.as_str()),
                (old.as_str(), ""),
                (&old, &new),
                (&new, &old),
                (&new, &new),
            ] {
                let mode = LineCompareMode::Exact;
                let want = unified_diff_hunks(
                    MergeDiff::new(a.into(), b.into()),
                    DIFF_CONTEXT_LINES,
                    mode,
                );
                let got = line_hunks(a.as_bytes(), b.as_bytes(), mode);
                assert_eq!(got.len(), want.len());
                let len = got.iter().map(|h| h.lines.len()).sum::<usize>();
                for limit in 0..=len + 1 {
                    let short = limited_line_hunks(a.as_bytes(), b.as_bytes(), mode, limit);
                    assert!(short.len() <= got.len());
                    let mut consumed = 0;
                    for (full, partial) in got.iter().zip(&short) {
                        let n = full.lines.len().min(limit - consumed);
                        assert!(n > 0);
                        assert_eq!(partial.lines, full.lines[..n]);
                        assert_eq!(partial.left_line_range.start, full.left_line_range.start);
                        assert_eq!(partial.right_line_range.start, full.right_line_range.start);
                        consumed += n;
                    }
                    assert_eq!(consumed, limit.min(len));
                }
                for (h, expected) in got.iter().zip(want) {
                    assert_eq!(h.left_line_range, expected.left_line_range);
                    assert_eq!(h.right_line_range, expected.right_line_range);
                    assert_eq!(h.lines.len(), expected.lines.len());
                    for (&(kind, bytes), (ty, tokens)) in h.lines.iter().zip(expected.lines) {
                        let k = match ty {
                            DiffLineType::Context => DiffLineKind::Context,
                            DiffLineType::Added => DiffLineKind::Added,
                            DiffLineType::Removed => DiffLineKind::Removed,
                        };
                        assert_eq!(kind, k);
                        assert_eq!(
                            bytes,
                            tokens
                                .into_iter()
                                .flat_map(|(_, t)| t.iter().copied())
                                .collect::<Vec<_>>()
                        );
                    }
                }
            }
        }
    }
}
