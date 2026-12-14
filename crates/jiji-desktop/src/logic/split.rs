//! The split panel's selection model: which files, hunks or single lines
//! of a change are checked, what that sends to the backend, and when a
//! selection is ready to run.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use jiji_core::snapshot::{
    ChangeDiff, DiffHunk, DiffLineKind, FileDiff, FileDiffContent, SplitHunk,
    SplitSelection,
};

/// One hunk's part in a selection: all of it, or some of its changed
/// lines (indices into the hunk's lines).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkPick {
    All,
    Lines(BTreeSet<u32>),
}

/// One file's part in a selection: the whole file, or some of its hunks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitPick {
    All,
    Hunks(BTreeMap<usize, HunkPick>),
}

pub type Selection = HashMap<String, SplitPick>;

pub fn file_hunks(file: &FileDiff) -> &[DiffHunk] {
    match &file.content {
        FileDiffContent::Text { hunks, .. } => hunks,
        _ => &[],
    }
}

/// A complete text diff can be divided between hunks or within a single
/// hunk that contains multiple changed lines.
pub fn can_select_hunks(file: &FileDiff) -> bool {
    match &file.content {
        FileDiffContent::Text {
            hunks,
            truncated: false,
            ..
        } if !file.has_conflict => match hunks.as_slice() {
            [] => false,
            [one] => can_select_lines(one),
            _ => true,
        },
        _ => false,
    }
}

pub fn changed_line_indices(hunk: &DiffHunk) -> Vec<u32> {
    hunk.lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.kind != DiffLineKind::Context)
        .map(|(index, _)| index as u32)
        .collect()
}

pub fn can_select_lines(hunk: &DiffHunk) -> bool {
    hunk.lines
        .iter()
        .filter(|line| line.kind != DiffLineKind::Context)
        .nth(1)
        .is_some()
}

/// A hunk's unified-diff coordinates, as the backend verifies them.
pub fn hunk_coords(hunk: &DiffHunk) -> SplitHunk {
    let count = |skip: DiffLineKind| hunk.lines.iter().filter(|l| l.kind != skip).count() as u32;
    SplitHunk {
        old_start: hunk.old_start,
        new_start: hunk.new_start,
        old_lines: count(DiffLineKind::Added),
        new_lines: count(DiffLineKind::Removed),
        lines: None,
    }
}

pub fn hunk_label(hunk: &DiffHunk) -> String {
    let c = hunk_coords(hunk);
    format!(
        "@@ -{},{} +{},{}",
        c.old_start, c.old_lines, c.new_start, c.new_lines
    )
}

pub fn hunk_stats(hunk: &DiffHunk) -> (u32, u32) {
    let count = |kind: DiffLineKind| hunk.lines.iter().filter(|l| l.kind == kind).count() as u32;
    (count(DiffLineKind::Added), count(DiffLineKind::Removed))
}

/// A checkbox in the diff. The indices always refer to the original hunk,
/// independent of folding, expanded context, wrapping or side-by-side pairing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    File,
    Hunk(usize),
    Line(usize, u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Preselect {
    pub commit_id: String,
    pub path: String,
    pub part: Part,
}

impl Part {
    pub fn checked(self, pick: Option<&SplitPick>) -> Option<bool> {
        let hunks = match pick {
            None => return Some(false),
            Some(SplitPick::All) => return Some(true),
            Some(SplitPick::Hunks(hunks)) => hunks,
        };
        let index = match self {
            Self::File => return None,
            Self::Hunk(i) | Self::Line(i, _) => i,
        };
        match hunks.get(&index) {
            None => Some(false),
            Some(HunkPick::All) => Some(true),
            Some(HunkPick::Lines(lines)) => match self {
                Self::Line(_, line) => Some(lines.contains(&line)),
                _ => None,
            },
        }
    }

    pub fn toggle(self, selection: &mut Selection, file: &FileDiff) {
        match self {
            Self::File => toggle_file(selection, &file.path),
            Self::Hunk(i) => toggle_hunk(selection, &file.path, i, file_hunks(file).len()),
            Self::Line(i, line) => toggle_line(selection, file, i, line),
        }
    }
}

pub fn toggle_file(selection: &mut Selection, path: &str) {
    if selection.remove(path) != Some(SplitPick::All) {
        selection.insert(path.to_owned(), SplitPick::All);
    }
}

fn materialize(current: Option<&SplitPick>, hunk_count: usize) -> BTreeMap<usize, HunkPick> {
    match current {
        Some(SplitPick::All) => (0..hunk_count).map(|i| (i, HunkPick::All)).collect(),
        Some(SplitPick::Hunks(map)) => map.clone(),
        None => BTreeMap::new(),
    }
}

/// Every hunk fully picked is the whole file; nothing picked is no entry.
fn normalize(map: BTreeMap<usize, HunkPick>, hunk_count: usize) -> Option<SplitPick> {
    if map.is_empty() {
        None
    } else if map.len() == hunk_count && map.values().all(|pick| *pick == HunkPick::All) {
        Some(SplitPick::All)
    } else {
        Some(SplitPick::Hunks(map))
    }
}

fn store(selection: &mut Selection, path: &str, pick: Option<SplitPick>) {
    match pick {
        Some(pick) => {
            selection.insert(path.to_owned(), pick);
        }
        None => {
            selection.remove(path);
        }
    }
}

pub fn toggle_hunk(selection: &mut Selection, path: &str, index: usize, hunk_count: usize) {
    let mut map = materialize(selection.get(path), hunk_count);
    if map.remove(&index) != Some(HunkPick::All) {
        map.insert(index, HunkPick::All);
    }
    store(selection, path, normalize(map, hunk_count));
}

pub fn toggle_line(selection: &mut Selection, file: &FileDiff, hunk_index: usize, line_index: u32) {
    let hunks = file_hunks(file);
    let Some(hunk) = hunks.get(hunk_index) else {
        return;
    };
    let mut map = materialize(selection.get(&file.path), hunks.len());
    let changed = changed_line_indices(hunk);
    let mut set: BTreeSet<u32> = match map.get(&hunk_index) {
        Some(HunkPick::All) => changed.iter().copied().collect(),
        Some(HunkPick::Lines(lines)) => lines.clone(),
        None => BTreeSet::new(),
    };
    if !set.remove(&line_index) {
        set.insert(line_index);
    }
    if set.is_empty() {
        map.remove(&hunk_index);
    } else if set.len() == changed.len() {
        map.insert(hunk_index, HunkPick::All);
    } else {
        map.insert(hunk_index, HunkPick::Lines(set));
    }
    store(selection, &file.path, normalize(map, hunks.len()));
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SplitSummary {
    /// Files checked whole.
    pub whole: usize,
    /// Files with only some hunks or lines checked.
    pub partial: usize,
    pub hunks: usize,
    pub lines: usize,
    /// Every file is fully checked: nothing would be left behind.
    pub all_covered: bool,
    /// Something is checked and something is left: a split can run.
    pub valid: bool,
}

pub fn split_summary(diff: &ChangeDiff, selection: &Selection) -> SplitSummary {
    let mut summary = SplitSummary::default();
    for file in &diff.files {
        match selection.get(&file.path) {
            None => {}
            Some(SplitPick::All) => summary.whole += 1,
            Some(SplitPick::Hunks(map)) => {
                summary.partial += 1;
                for pick in map.values() {
                    match pick {
                        HunkPick::All => summary.hunks += 1,
                        HunkPick::Lines(lines) => summary.lines += lines.len(),
                    }
                }
            }
        }
    }
    summary.all_covered = !diff.truncated && summary.whole > 0 && summary.whole == diff.files.len();
    summary.valid = summary.whole + summary.partial > 0 && !summary.all_covered;
    summary
}

/// Build the complete selection in diff order or refuse it. A page can
/// contain just the beginning of a file, so every reviewed hunk uses the
/// pinned review's coordinates, including partially loaded files.
pub fn split_payload(
    files: &[FileDiff],
    selection: &Selection,
    review: Option<&jiji_core::review::Status>,
) -> Option<Vec<SplitSelection>> {
    let mut result = Vec::with_capacity(selection.len());
    for (file_index, file) in files.iter().enumerate() {
        let Some(pick) = selection.get(&file.path) else {
            continue;
        };
        let hunks = match pick {
            SplitPick::All => None,
            SplitPick::Hunks(picks) => {
                let mark = if let Some(status) = review {
                    Some(
                        status
                            .files
                            .get(file_index)
                            .filter(|f| f.path == file.path)?,
                    )
                } else {
                    if let FileDiffContent::Text {
                        truncated: true, ..
                    } = &file.content
                    {
                        return None;
                    }
                    None
                };
                let mut ranges = Vec::with_capacity(picks.len());
                for (&index, pick) in picks {
                    let mut range = if let Some(mark) = mark {
                        mark.hunks.get(index)?.range.clone()
                    } else {
                        hunk_coords(file_hunks(file).get(index)?)
                    };
                    if let HunkPick::Lines(lines) = pick {
                        range.lines = Some(lines.iter().copied().collect());
                    }
                    ranges.push(range);
                }
                Some(ranges)
            }
        };
        result.push(SplitSelection {
            path: file.path.clone(),
            hunks,
        });
    }
    (result.len() == selection.len()).then_some(result)
}

/// Whether the panel may run: a new change needs something on each side;
/// moving into an existing change needs a selection and a destination.
pub fn selection_ready(summary: &SplitSummary, into: Option<Option<&str>>) -> bool {
    match into {
        None => summary.valid,
        Some(destination) => summary.whole + summary.partial > 0 && destination.is_some(),
    }
}

/// A change can split when there is more than one thing to tell apart.
pub fn splittable(files: &[FileDiff]) -> bool {
    files.len() >= 2 || (files.len() == 1 && can_select_hunks(&files[0]))
}

pub fn movable(files: &[FileDiff]) -> bool {
    !files.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiji_core::snapshot::{DiffLine, FileStatus};

    fn hunk(start: u32) -> DiffHunk {
        use DiffLineKind::*;
        DiffHunk {
            old_start: start,
            new_start: start,
            context: None,
            lines: vec![
                DiffLine::plain(Context, "a"),
                DiffLine::plain(Removed, "b"),
                DiffLine::plain(Added, "  c"),
                DiffLine::plain(Added, "d"),
            ],
        }
    }

    fn file(path: &str, hunks: usize) -> FileDiff {
        FileDiff {
            path: path.into(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: false,
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks: (0..hunks).map(|i| hunk(10 * (i as u32 + 1))).collect(),
                truncated: false,
            },
        }
    }

    #[test]
    fn hunks_describe_themselves() {
        let h = hunk(10);
        assert_eq!(hunk_label(&h), "@@ -10,2 +10,3");
        assert_eq!(hunk_stats(&h), (2, 1));
        assert_eq!(changed_line_indices(&h), [1, 2, 3]);
    }

    #[test]
    fn picking_every_hunk_or_line_collapses_to_the_whole() {
        let f = file("a.rs", 2);
        let mut selection = Selection::new();
        toggle_hunk(&mut selection, "a.rs", 0, 2);
        assert!(matches!(selection["a.rs"], SplitPick::Hunks(_)));
        toggle_hunk(&mut selection, "a.rs", 1, 2);
        assert_eq!(selection["a.rs"], SplitPick::All);
        // Unpicking one line of a whole file leaves the rest picked.
        toggle_line(&mut selection, &f, 0, 2);
        let SplitPick::Hunks(map) = &selection["a.rs"] else {
            panic!("partial");
        };
        assert_eq!(map[&0], HunkPick::Lines(BTreeSet::from([1, 3])));
        assert_eq!(map[&1], HunkPick::All);
        // Picking it back restores the whole file.
        toggle_line(&mut selection, &f, 0, 2);
        assert_eq!(selection["a.rs"], SplitPick::All);
        toggle_file(&mut selection, "a.rs");
        assert!(selection.is_empty());
    }

    #[test]
    fn a_split_needs_something_on_each_side() {
        let mut change = diff([file("a.rs", 2), file("b.rs", 1)]);
        let mut selection = Selection::new();
        assert!(!split_summary(&change, &selection).valid);
        toggle_file(&mut selection, "a.rs");
        let summary = split_summary(&change, &selection);
        assert!(summary.valid && !summary.all_covered);
        assert!(selection_ready(&summary, None));
        // Moving into an existing change needs a destination instead.
        assert!(!selection_ready(&summary, Some(None)));
        assert!(selection_ready(&summary, Some(Some("kx"))));
        toggle_file(&mut selection, "b.rs");
        let summary = split_summary(&change, &selection);
        assert!(summary.all_covered && !summary.valid);
        // Everything may still move into another change.
        assert!(selection_ready(&summary, Some(Some("kx"))));
        // Selecting every displayed row still leaves the unlisted files behind.
        change.truncated = true;
        let summary = split_summary(&change, &selection);
        assert!(summary.valid && !summary.all_covered);
    }

    #[test]
    fn the_payload_carries_coordinates_for_partial_files() {
        let files = [file("a.rs", 2), file("b.rs", 1)];
        let mut selection = Selection::new();
        toggle_file(&mut selection, "b.rs");
        toggle_line(&mut selection, &files[0], 1, 1);
        let payload = split_payload(&files, &selection, None).unwrap();
        assert_eq!(payload.len(), 2);
        let hunks = payload[0].hunks.as_ref().unwrap();
        assert_eq!(hunks.len(), 1);
        assert_eq!(
            (hunks[0].old_start, hunks[0].old_lines, hunks[0].new_lines),
            (20, 2, 3)
        );
        assert_eq!(hunks[0].lines, Some(vec![1]));
        assert_eq!(payload[1], SplitSelection::whole("b.rs"));
    }

    #[test]
    fn a_page_with_only_the_first_hunk_cannot_drop_a_later_reviewed_pick() {
        use jiji_core::review::{File, Hunk, Status};
        let mut page = file("a.rs", 1);
        if let FileDiffContent::Text { truncated, .. } = &mut page.content {
            *truncated = true;
        }
        let files = [page];
        let selected = Selection::from([(
            "a.rs".into(),
            hunks(&[(0, lines(&[2])), (2, HunkPick::All)]),
        )]);
        let mut review = Status {
            change_id: "change".into(),
            commit_id: "commit".into(),
            version: 1,
            notes: vec![],
            missing_paths: vec![],
            files: vec![File {
                path: "a.rs".into(),
                owners: vec![],
                outdated: vec![],
                hunks: (1..=3)
                    .map(|number| Hunk {
                        number,
                        range: hunk_coords(&hunk(10 * number as u32)),
                        owners: vec![],
                    })
                    .collect(),
            }],
        };
        assert!(split_payload(&files, &selected, None).is_none());
        let payload = split_payload(&files, &selected, Some(&review)).unwrap();
        assert_eq!(
            payload[0].hunks,
            Some(vec![coords(10, 2, 3, Some(&[2])), coords(30, 2, 3, None)])
        );
        review.files[0].hunks.pop();
        assert!(split_payload(&files, &selected, Some(&review)).is_none());
        review.files.clear();
        assert!(split_payload(&[], &selected, Some(&review)).is_none());
    }

    #[test]
    fn one_file_splits_by_hunk_or_by_line() {
        assert!(splittable(&[file("a.rs", 2)]));
        let single = file("a.rs", 1);
        assert!(splittable(std::slice::from_ref(&single)));
        let mut selection = Selection::new();
        toggle_line(&mut selection, &single, 0, 2);
        let payload = split_payload(&[single], &selection, None).unwrap();
        assert_eq!(payload[0].hunks.as_ref().unwrap()[0].lines, Some(vec![2]));
        assert!(splittable(&[file("a.rs", 1), file("b.rs", 1)]));
        assert!(movable(&[file("a.rs", 1)]) && !movable(&[]));
        let mut conflicted = file("a.rs", 2);
        conflicted.has_conflict = true;
        assert!(!can_select_hunks(&conflicted));
    }

    // ── Ported from the Tauri app's split.test.ts ──

    /// Context, a replaced line, context; then context and an added tail.
    fn two_hunks() -> Vec<DiffHunk> {
        use DiffLineKind::*;
        vec![
            DiffHunk {
                old_start: 1,
                new_start: 1,
                context: None,
                lines: vec![
                    DiffLine::plain(Context, "x"),
                    DiffLine::plain(Removed, "old"),
                    DiffLine::plain(Added, "new"),
                    DiffLine::plain(Context, "x"),
                ],
            },
            DiffHunk {
                old_start: 10,
                new_start: 10,
                context: None,
                lines: vec![
                    DiffLine::plain(Context, "x"),
                    DiffLine::plain(Added, "tail"),
                ],
            },
        ]
    }

    fn text(path: &str, hunks: Vec<DiffHunk>) -> FileDiff {
        FileDiff {
            path: path.into(),
            status: FileStatus::Modified,
            renamed_from: None,
            has_conflict: false,
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks,
                truncated: false,
            },
        }
    }

    fn a_and_b() -> [FileDiff; 2] {
        [
            text("a.ts", two_hunks()),
            text("b.ts", vec![two_hunks()[0].clone()]),
        ]
    }

    fn diff(files: impl Into<Vec<FileDiff>>) -> ChangeDiff {
        ChangeDiff {
            id: "a".into(),
            from: None,
            files: files.into(),
            truncated: false,
        }
    }

    fn hunks(picks: &[(usize, HunkPick)]) -> SplitPick {
        SplitPick::Hunks(picks.iter().cloned().collect())
    }

    fn lines(picked: &[u32]) -> HunkPick {
        HunkPick::Lines(picked.iter().copied().collect())
    }

    fn coords(old_start: u32, old_lines: u32, new_lines: u32, picked: Option<&[u32]>) -> SplitHunk {
        SplitHunk {
            old_start,
            new_start: old_start,
            old_lines,
            new_lines,
            lines: picked.map(<[u32]>::to_vec),
        }
    }

    #[test]
    fn only_complete_clean_text_with_separable_edits_offers_picks() {
        assert!(can_select_hunks(&text("a.ts", two_hunks())));
        let [replacement, addition] = two_hunks().try_into().unwrap();
        assert!(can_select_hunks(&text("a.ts", vec![replacement])));
        assert!(!can_select_hunks(&text("a.ts", vec![addition])));
        // Conflict markers are not the file's content.
        let conflicted = FileDiff {
            has_conflict: true,
            ..text("a.ts", two_hunks())
        };
        assert!(!can_select_hunks(&conflicted));
        // A trimmed hunk list is not the diff the backend will see.
        let trimmed = FileDiff {
            content: FileDiffContent::Text {
                gaps: vec![],
                hunks: two_hunks(),
                truncated: true,
            },
            ..text("a.ts", vec![])
        };
        assert!(!can_select_hunks(&trimmed));
        let binary = FileDiff {
            content: FileDiffContent::Binary {
                old_size: None,
                new_size: Some(16),
            },
            ..text("a.bin", vec![])
        };
        assert!(!can_select_hunks(&binary));
    }

    #[test]
    fn a_hunk_counts_context_on_both_sides_and_titles_itself() {
        let [first, second] = <[DiffHunk; 2]>::try_from(two_hunks()).unwrap();
        assert_eq!(hunk_coords(&first), coords(1, 3, 3, None));
        assert_eq!(hunk_coords(&second), coords(10, 1, 2, None));
        assert_eq!(hunk_label(&second), "@@ -10,1 +10,2");
    }

    #[test]
    fn file_and_hunk_picks_settle_into_the_simplest_form() {
        let mut selection = Selection::new();
        toggle_file(&mut selection, "a.ts");
        assert_eq!(selection["a.ts"], SplitPick::All);
        toggle_file(&mut selection, "a.ts");
        assert!(selection.is_empty());
        // A partly picked file ticks to whole.
        selection.insert("a.ts".into(), hunks(&[(0, HunkPick::All)]));
        toggle_file(&mut selection, "a.ts");
        assert_eq!(selection["a.ts"], SplitPick::All);

        let mut selection = Selection::new();
        toggle_hunk(&mut selection, "a.ts", 0, 2);
        assert_eq!(selection["a.ts"], hunks(&[(0, HunkPick::All)]));
        // Every hunk picked is the whole file…
        toggle_hunk(&mut selection, "a.ts", 1, 2);
        assert_eq!(selection["a.ts"], SplitPick::All);
        // …and one unticked from the whole leaves the rest.
        let mut whole = Selection::from([("a.ts".to_owned(), SplitPick::All)]);
        toggle_hunk(&mut whole, "a.ts", 0, 3);
        assert_eq!(
            whole["a.ts"],
            hunks(&[(1, HunkPick::All), (2, HunkPick::All)])
        );
        // The last hunk unticked unticks the file.
        let mut last = Selection::from([("a.ts".to_owned(), hunks(&[(1, HunkPick::All)]))]);
        toggle_hunk(&mut last, "a.ts", 1, 2);
        assert!(last.is_empty());
        // A hunk with some lines picked ticks to whole, as a file does.
        let mut some = Selection::from([("a.ts".to_owned(), hunks(&[(0, lines(&[1]))]))]);
        toggle_hunk(&mut some, "a.ts", 0, 2);
        assert_eq!(some["a.ts"], hunks(&[(0, HunkPick::All)]));
    }

    #[test]
    fn line_picks_settle_through_the_hunk_and_the_file() {
        let file = text("a.ts", two_hunks());
        assert_eq!(changed_line_indices(&two_hunks()[0]), [1, 2]);
        let mut selection = Selection::new();
        toggle_line(&mut selection, &file, 0, 1);
        assert_eq!(selection["a.ts"], hunks(&[(0, lines(&[1]))]));
        // Every changed line of the hunk is the hunk.
        toggle_line(&mut selection, &file, 0, 2);
        assert_eq!(selection["a.ts"], hunks(&[(0, HunkPick::All)]));
        // Every hunk whole is the file.
        let mut nearly = Selection::from([(
            "a.ts".to_owned(),
            hunks(&[(0, lines(&[1])), (1, HunkPick::All)]),
        )]);
        toggle_line(&mut nearly, &file, 0, 2);
        assert_eq!(nearly["a.ts"], SplitPick::All);
        // A line unticked from the whole file leaves the rest of it.
        let mut whole = Selection::from([("a.ts".to_owned(), SplitPick::All)]);
        toggle_line(&mut whole, &file, 0, 2);
        assert_eq!(
            whole["a.ts"],
            hunks(&[(0, lines(&[1])), (1, HunkPick::All)])
        );
        // The hunk's last line unticked drops the hunk; the file's, the file.
        let mut one = Selection::from([("a.ts".to_owned(), hunks(&[(0, lines(&[1]))]))]);
        toggle_line(&mut one, &file, 0, 1);
        assert!(one.is_empty());
        let mut two = Selection::from([(
            "a.ts".to_owned(),
            hunks(&[(0, lines(&[1])), (1, HunkPick::All)]),
        )]);
        toggle_line(&mut two, &file, 0, 1);
        assert_eq!(two["a.ts"], hunks(&[(1, HunkPick::All)]));
    }

    #[test]
    fn lines_are_offered_where_a_hunk_changes_more_than_one() {
        assert!(can_select_lines(&two_hunks()[0]));
        // One changed line is the hunk.
        assert!(!can_select_lines(&two_hunks()[1]));
    }

    #[test]
    fn the_summary_needs_something_checked_and_something_left() {
        let change = diff(a_and_b());
        let summary = |selection: Selection| split_summary(&change, &selection);
        assert!(!summary(Selection::new()).valid);
        let all_a = Selection::from([("a.ts".to_owned(), SplitPick::All)]);
        assert!(!split_summary(&diff([]), &all_a).valid);
        let partial = summary(Selection::from([(
            "a.ts".to_owned(),
            hunks(&[(1, HunkPick::All)]),
        )]));
        assert_eq!(
            (
                partial.whole,
                partial.partial,
                partial.hunks,
                partial.lines,
                partial.valid
            ),
            (0, 1, 1, 0, true)
        );
        // Picked lines count apart from whole hunks.
        let picked = summary(Selection::from([(
            "a.ts".to_owned(),
            hunks(&[(0, lines(&[1, 2])), (1, HunkPick::All)]),
        )]));
        assert_eq!(
            (
                picked.whole,
                picked.partial,
                picked.hunks,
                picked.lines,
                picked.valid
            ),
            (0, 1, 1, 2, true)
        );
        // Every file whole leaves nothing behind…
        let covered = summary(Selection::from([
            ("a.ts".to_owned(), SplitPick::All),
            ("b.ts".to_owned(), SplitPick::All),
        ]));
        assert_eq!(
            (covered.whole, covered.all_covered, covered.valid),
            (2, true, false)
        );
        // …but a partly picked file leaves its other hunks behind.
        let mixed = summary(Selection::from([
            ("a.ts".to_owned(), hunks(&[(0, HunkPick::All)])),
            ("b.ts".to_owned(), SplitPick::All),
        ]));
        assert_eq!(
            (mixed.whole, mixed.partial, mixed.all_covered, mixed.valid),
            (1, 1, false, true)
        );
    }

    #[test]
    fn the_payload_sends_whole_files_whole_and_hunks_by_coordinates_in_diff_order() {
        let files = a_and_b();
        let payload = split_payload(
            &files,
            &Selection::from([
                ("b.ts".to_owned(), SplitPick::All),
                (
                    "a.ts".to_owned(),
                    hunks(&[(1, HunkPick::All), (0, HunkPick::All)]),
                ),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(
            payload,
            [
                SplitSelection {
                    path: "a.ts".into(),
                    hunks: Some(vec![coords(1, 3, 3, None), coords(10, 1, 2, None)]),
                },
                SplitSelection::whole("b.ts"),
            ]
        );
    }

    #[test]
    fn a_line_picked_hunk_sends_its_sorted_lines_beside_whole_ones() {
        let files = a_and_b();
        let payload = split_payload(
            &files,
            &Selection::from([
                (
                    "a.ts".to_owned(),
                    hunks(&[(1, HunkPick::All), (0, lines(&[2, 1]))]),
                ),
                ("b.ts".to_owned(), SplitPick::All),
            ]),
            None,
        )
        .unwrap();
        assert_eq!(
            payload[0].hunks,
            Some(vec![coords(1, 3, 3, Some(&[1, 2])), coords(10, 1, 2, None)])
        );
        assert_eq!(payload[1], SplitSelection::whole("b.ts"));
    }

    #[test]
    fn a_change_splits_with_several_files_or_one_with_hunks_to_tell_apart() {
        assert!(splittable(&[
            text("a.ts", two_hunks()),
            text("b.ts", vec![])
        ]));
        assert!(splittable(&[text("a.ts", two_hunks())]));
        assert!(splittable(&[text("a.ts", vec![two_hunks()[0].clone()])]));
        assert!(!splittable(&[text("a.ts", vec![two_hunks()[1].clone()])]));
        assert!(!splittable(&[]));
    }

    #[test]
    fn a_new_change_needs_a_remainder_and_a_move_needs_a_destination() {
        let change = diff(a_and_b());
        let some = split_summary(
            &change,
            &Selection::from([("a.ts".to_owned(), SplitPick::All)]),
        );
        assert!(selection_ready(&some, None));
        assert!(!selection_ready(&some, Some(None)));
        assert!(selection_ready(&some, Some(Some("dest"))));
        // Everything may move into another change, but nothing may not.
        let all = split_summary(
            &change,
            &Selection::from([
                ("a.ts".to_owned(), SplitPick::All),
                ("b.ts".to_owned(), SplitPick::All),
            ]),
        );
        assert!(all.all_covered);
        assert!(!selection_ready(&all, None));
        assert!(selection_ready(&all, Some(Some("dest"))));
        let none = split_summary(&change, &Selection::new());
        assert!(!selection_ready(&none, Some(Some("dest"))));
    }
}
