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

mod session;
mod session_cache;
pub mod tool;
pub(super) use session::ReadCache;
pub use session::{DiffSession, DiffStat};

pub(super) fn build_change_detail(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
) -> Result<ChangeDetail, BackendError> {
    Ok(DiffSession::open(
        repo,
        None,
        change_id,
        LineCompareMode::Exact,
        Comparison::Trees,
        None,
    )?
    .detail())
}

pub(super) fn build_change_diff(
    repo: &Arc<ReadonlyRepo>,
    change_id: &str,
    mode: LineCompareMode,
) -> Result<ChangeDiff, BackendError> {
    DiffSession::open(repo, None, change_id, mode, Comparison::Trees, None)?.full()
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
    DiffSession::open(
        repo,
        Some(from_change_id),
        to_change_id,
        mode,
        comparison,
        None,
    )?
    .full()
}

/// MIME type for paths whose extension marks an image the diff shows
/// inline; None for everything else.
pub fn image_mime(path: &str) -> Option<&'static str> {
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
    file_limit: usize,
    lines: usize,
    images: usize,
    /// Paged readers can resume at an image instead of permanently
    /// withholding a side that fits on a fresh page.
    defer_images: bool,
    context: usize,
    skipped_context: bool,
}

impl DiffBudget {
    fn keep_bytes(&mut self, bytes: &[u8]) -> String {
        if bytes.len() > self.context {
            self.skipped_context = true;
            return String::new();
        }
        self.keep(String::from_utf8_lossy(bytes).into_owned())
    }

    fn keep(&mut self, text: String) -> String {
        if text.len() > self.context {
            self.skipped_context = true;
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
    diff_parts(path, renamed_from, left, right, mode, budget, None)
}

fn diff_parts(
    path: &RepoPath,
    renamed_from: Option<&str>,
    left: GitDiffPart,
    right: GitDiffPart,
    mode: LineCompareMode,
    budget: &mut DiffBudget,
    ranges: Option<&[jj_lib::diff::DiffHunkRange]>,
) -> Result<FileDiffContent, BackendError> {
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
            if budget.defer_images {
                // Reserve both sides together before encoding either.
                // Oversized images are always metadata-only and cost no
                // inline bytes, even on a fresh page.
                let needed: usize = [&left, &right]
                    .iter()
                    .filter(|part| part.mode.is_some())
                    .map(|part| part.content.contents.len())
                    .filter(|&size| size <= MAX_IMAGE_INLINE_BYTES)
                    .sum();
                if needed > budget.images {
                    return Ok(FileDiffContent::Omitted);
                }
            }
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
    if left.content.contents.len() > budget.file_limit
        || right.content.contents.len() > budget.file_limit
    {
        return Ok(FileDiffContent::TooLarge {
            old_size: left.mode.map(|_| left.content.contents.len() as u64),
            new_size: right.mode.map(|_| right.content.contents.len() as u64),
        });
    }

    let (old, new) = (&left.content.contents, &right.content.contents);
    let raw_hunks = if let Some(parts) = ranges.filter(|r| {
        r.last()
            .is_some_and(|part| part.ranges[0].end == old.len() && part.ranges[1].end == new.len())
    }) {
        hunks::from_ranges(old, new, parts.iter().cloned(), budget.lines + 1)
    } else {
        hunks::limited_line_hunks(old, new, mode, budget.lines + 1)
    };

    // Hunk labels come from the side that still has content: the new
    // side, except for deletions.
    let family = crate::funcname::FuncFamily::of(path.as_internal_file_string());
    let label_old_side =
        right.content.contents.is_empty() && !left.content.contents.is_empty();
    let mut label_text: &[u8] = if label_old_side { old } else { new };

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
            let preceding = hunks::take_lines(&mut label_text, start - previous_start);
            if let Some(label) = crate::funcname::nearest(preceding.rsplit(|&b| b == b'\n'), family)
            {
                context = Some(label);
            }
            previous_start = start;
        }
        let lines = hunk
            .lines
            .iter()
            .take(take)
            .map(|&(kind, bytes)| (kind, line_text(bytes)));
        hunks.push(DiffHunk {
            old_start: hunk.left_line_range.start as u32 + 1,
            new_start: hunk.right_line_range.start as u32 + 1,
            context: context.clone(),
            lines: crate::intraline::refine_owned(lines),
        });
    }
    let mut gaps = Vec::new();
    if !hunks_truncated && !hunks.is_empty() && budget.context > 0 {
        let mut tail: &[u8] = new;
        let mut cursor = 0;
        for hunk in &raw_hunks {
            let range = &hunk.right_line_range;
            gaps.push(budget.keep_bytes(hunks::take_lines(&mut tail, range.start - cursor)));
            hunks::take_lines(&mut tail, range.len());
            cursor = range.end;
        }
        gaps.push(budget.keep_bytes(tail));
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

    conflict_sections(
        &hunks,
        |i| file.labels.get_add(i).map(str::to_owned),
        || conflicts::revision(file, &options.merge),
        budget,
    )
}

fn conflict_sections<T: AsRef<[u8]>>(
    hunks: &[Merge<T>],
    label: impl Fn(usize) -> Option<String>,
    revision: impl FnOnce() -> Option<String>,
    budget: &mut DiffBudget,
) -> Option<FileDiffContent> {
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
            let mut lines = content.as_ref().split_inclusive(|b| *b == b'\n');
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
                        label: label(index),
                        lines: conflict_side(base.as_ref(), side.as_ref(), &mut remaining)?,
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
        revision: (!truncated).then(revision).flatten(),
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
    Some(crate::intraline::refine_owned(lines))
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
        return FileDiffContent::TooLarge {
            old_size: None,
            new_size: None,
        };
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

/// Compare two exact file versions including across a rename. This is a
/// read-only comparison. It must never be used as an editable selection.
pub fn compare_files(
    a: &crate::inspect::Version,
    b: &crate::inspect::Version,
) -> Result<ChangeDiff, BackendError> {
    let part = |side: &crate::inspect::Version| GitDiffPart {
        mode: (!side.absent).then_some(if side.executable { "100755" } else { "100644" }),
        hash: String::new(),
        content: jj_lib::diff_presentation::FileContent {
            is_binary: !side.absent && side.text().is_none(),
            contents: side.bytes.as_slice().into(),
        },
    };
    let renamed_from = (a.key.path != b.key.path).then(|| a.key.path.clone());
    let status = if a.absent {
        FileStatus::Added
    } else if b.absent {
        FileStatus::Removed
    } else if renamed_from.is_some() {
        FileStatus::Renamed
    } else {
        FileStatus::Modified
    };
    let path = RepoPath::from_internal_string(&b.key.path).map_err(snapshot_err)?;
    let files = if a.bytes == b.bytes
        && a.absent == b.absent
        && a.executable == b.executable
        && renamed_from.is_none()
    {
        vec![]
    } else {
        let content = diff_parts(
            path,
            renamed_from.as_deref(),
            part(a),
            part(b),
            LineCompareMode::Exact,
            &mut DiffBudget::new(true),
            None,
        )?;
        vec![FileDiff {
            path: b.key.path.clone(),
            status,
            renamed_from,
            has_conflict: false,
            content,
        }]
    };
    Ok(ChangeDiff {
        id: b.key.commit_id.clone(),
        from: Some(a.key.commit_id.clone()),
        files,
        truncated: false,
    })
}
