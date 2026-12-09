//! The list of changes a header tray picks from (a rebase destination, a
//! comparison base, the change a selection moves into): what each row is
//! called, what the filter finds, and what is chosen when rows can be
//! marked. No UI types.

use jiji_core::snapshot::{ConflictKind, GraphNode, RepoSnapshot};

/// One name a row of the list wears.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowLabel {
    /// A local bookmark's name, or a remote one's qualified name
    /// (`main@origin`).
    pub text: String,
    /// It names trunk, and is drawn as trunk's label is.
    pub trunk: bool,
    /// A position on a remote, not a bookmark here.
    pub remote: bool,
}

/// A qualified remote bookmark's name without its remote: `main` of
/// `main@origin`.
pub fn bare_name(qualified: &str) -> &str {
    qualified
        .rsplit_once('@')
        .map_or(qualified, |(name, _)| name)
}

/// The local bookmarks that are on this change. A node's `bookmarks` holds
/// one name that may not be: the backend puts trunk's bare name on trunk's
/// commit when no local bookmark of that name is there, so that the row
/// reads as trunk. The bookmark list tells the two apart.
pub fn local_bookmarks_on<'a>(snapshot: &RepoSnapshot, node: &'a GraphNode) -> Vec<&'a str> {
    let on_trunk = snapshot.trunk_target.as_deref() == Some(node.id.as_str());
    node.bookmarks
        .iter()
        .map(String::as_str)
        .filter(|name| {
            !(on_trunk && *name == snapshot.trunk_bookmark)
                || has_local_bookmark(snapshot, node, name)
        })
        .collect()
}

/// Whether the bookmark list has a local bookmark `name` on `node`: as its
/// target, or as one of the targets it is torn between.
fn has_local_bookmark(snapshot: &RepoSnapshot, node: &GraphNode, name: &str) -> bool {
    snapshot
        .bookmarks
        .iter()
        .any(|b| b.is_local && b.name == name && b.target == node.id)
        || snapshot.conflicts.iter().any(|c| {
            c.kind == ConflictKind::Bookmark
                && c.id.strip_prefix("bookmark-") == Some(name)
                && c.targets.contains(&node.id)
        })
}

/// The names a row wears, trunk's first: its local bookmarks, then each
/// remote bookmark on it that no local bookmark of the same name stands
/// for. So a branch that exists only on a remote has a name, and where a
/// local `main` has fallen behind, its row reads `main` and the remote's
/// reads `main@origin`.
pub fn row_labels(snapshot: &RepoSnapshot, node: &GraphNode) -> Vec<RowLabel> {
    let local = local_bookmarks_on(snapshot, node);
    let on_trunk = snapshot.trunk_target.as_deref() == Some(node.id.as_str());
    let mut labels: Vec<RowLabel> = local
        .iter()
        .map(|name| RowLabel {
            text: (*name).to_owned(),
            trunk: *name == snapshot.trunk_bookmark,
            remote: false,
        })
        .collect();
    for qualified in &node.remote_bookmarks {
        let name = bare_name(qualified);
        if local.contains(&name) || has_local_bookmark(snapshot, node, name) {
            continue;
        }
        labels.push(RowLabel {
            text: qualified.clone(),
            trunk: on_trunk && name == snapshot.trunk_bookmark,
            remote: true,
        });
    }
    labels.sort_by_key(|label| !label.trunk);
    labels
}

/// Whether the filter's text (lowercased) finds this row: by the start of
/// its id, anywhere in its description, or in any name on it. Every
/// qualified remote name counts, shown or not, so `main@origin` finds the
/// row that reads `main` where the two agree.
pub fn matches_filter(node: &GraphNode, query: &str) -> bool {
    let named = |names: &[String]| names.iter().any(|name| name.to_lowercase().contains(query));
    query.is_empty()
        || node.id.to_lowercase().starts_with(query)
        || node.description.to_lowercase().contains(query)
        || named(&node.bookmarks)
        || named(&node.remote_bookmarks)
}

/// What the list has chosen: the marked rows in the order they were
/// marked, or with none marked, the current row.
pub fn chosen<'a>(current: Option<&'a str>, marks: &'a [String]) -> Vec<&'a str> {
    if marks.is_empty() {
        current.into_iter().collect()
    } else {
        marks.iter().map(String::as_str).collect()
    }
}

/// Mark or unmark `id` (Space on the current row, ⌘-click on any). The
/// first mark also marks the current row, ahead of it: until then that row
/// was the choice, and a choice only grows.
pub fn toggle_mark(current: Option<&str>, marks: &mut Vec<String>, id: &str) {
    if let Some(at) = marks.iter().position(|mark| mark == id) {
        marks.remove(at);
        return;
    }
    if marks.is_empty() {
        marks.extend(current.filter(|current| *current != id).map(str::to_owned));
    }
    marks.push(id.to_owned());
}

/// "second", "third": a chosen row's place among a merge's parents, as it
/// is read out. The first parent is not in the list.
pub fn ordinal(place: usize) -> String {
    match place {
        1 => "first".into(),
        2 => "second".into(),
        3 => "third".into(),
        4 => "fourth".into(),
        5 => "fifth".into(),
        6 => "sixth".into(),
        7 => "seventh".into(),
        8 => "eighth".into(),
        9 => "ninth".into(),
        n => format!("number {n}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiji_core::snapshot::{BookmarkState, ConflictItem, NodeKind, SyncState};

    fn node(id: &str, bookmarks: &[&str], remote: &[&str]) -> GraphNode {
        GraphNode {
            id: id.into(),
            change_id: id.into(),
            commit_id: format!("c-{id}"),
            description: format!("change {id}"),
            author: "test".into(),
            timestamp: "2026-06-10T12:00:00Z".into(),
            kind: NodeKind::Mutable,
            parents: vec![],
            elided_parents: vec![],
            bookmarks: bookmarks.iter().map(|b| (*b).to_owned()).collect(),
            tags: vec![],
            is_empty: false,
            has_conflict: false,
            is_divergent: false,
            held: false,
            old_copies_held: false,
            remote_bookmarks: remote.iter().map(|b| (*b).to_owned()).collect(),
            parent_count: 1,
        }
    }

    fn local(name: &str, target: &str) -> BookmarkState {
        BookmarkState {
            name: name.into(),
            target: target.into(),
            remote: None,
            sync: SyncState::LocalOnly,
            is_trunk: false,
            is_local: true,
            tracked: false,
            is_merged: false,
            target_description: String::new(),
            target_author: String::new(),
            target_timestamp: String::new(),
            remote_has_unmerged: false,
        }
    }

    /// Trunk is `main`, and jj's `trunk()` is `ahead`.
    fn repo(nodes: Vec<GraphNode>, bookmarks: Vec<BookmarkState>) -> RepoSnapshot {
        RepoSnapshot {
            nodes,
            bookmarks,
            workstreams: vec![],
            conflicts: vec![],
            trunk_bookmark: "main".into(),
            trunk_target: Some("ahead".into()),
            working_copy: String::new(),
            working_copy_stands_for: None,
            ..jiji_core::mock::mock_snapshot(std::path::Path::new("/repo"))
        }
    }

    fn texts(labels: &[RowLabel]) -> Vec<(&str, bool, bool)> {
        labels
            .iter()
            .map(|label| (label.text.as_str(), label.trunk, label.remote))
            .collect()
    }

    #[test]
    fn a_stale_local_trunk_and_the_remotes_read_differently() {
        // The local main fell behind: it is on `behind`, and trunk() is
        // the remote's commit, which carries trunk's bare name with it.
        let snapshot = repo(
            vec![
                node("ahead", &["main"], &["main@origin"]),
                node("behind", &["main"], &[]),
            ],
            vec![local("main", "behind")],
        );
        let ahead = &snapshot.nodes[0];
        let behind = &snapshot.nodes[1];
        assert!(local_bookmarks_on(&snapshot, ahead).is_empty());
        assert_eq!(local_bookmarks_on(&snapshot, behind), ["main"]);
        assert_eq!(
            texts(&row_labels(&snapshot, ahead)),
            [("main@origin", true, true)]
        );
        assert_eq!(
            texts(&row_labels(&snapshot, behind)),
            [("main", true, false)]
        );
    }

    #[test]
    fn where_local_and_remote_agree_the_row_reads_the_local_name() {
        let snapshot = repo(
            vec![node(
                "ahead",
                &["main", "release"],
                &["main@origin", "main@upstream", "release@origin"],
            )],
            vec![local("main", "ahead"), local("release", "ahead")],
        );
        let row = &snapshot.nodes[0];
        assert_eq!(local_bookmarks_on(&snapshot, row), ["main", "release"]);
        assert_eq!(
            texts(&row_labels(&snapshot, row)),
            [("main", true, false), ("release", false, false)]
        );
        // The filter still finds it by the remote's name.
        assert!(matches_filter(row, "main@origin"));
        assert!(matches_filter(row, "release@o"));
    }

    #[test]
    fn a_branch_that_is_only_on_a_remote_names_its_row() {
        let snapshot = repo(
            vec![
                node("theirs", &[], &["alice/topic@origin", "alice/topic@fork"]),
                node("ahead", &["main"], &["zed@origin", "main@origin"]),
                node("plain", &[], &[]),
            ],
            vec![],
        );
        assert_eq!(
            texts(&row_labels(&snapshot, &snapshot.nodes[0])),
            [
                ("alice/topic@origin", false, true),
                ("alice/topic@fork", false, true)
            ]
        );
        // Trunk's name leads, whatever order the remote's branches come in.
        assert_eq!(
            texts(&row_labels(&snapshot, &snapshot.nodes[1])),
            [("main@origin", true, true), ("zed@origin", false, true)]
        );
        assert!(row_labels(&snapshot, &snapshot.nodes[2]).is_empty());
        // And the filter finds it by that name, whole or in part, where
        // it found nothing before.
        let theirs = &snapshot.nodes[0];
        assert!(matches_filter(theirs, "alice/topic@origin"));
        assert!(matches_filter(theirs, "topic"));
        assert!(matches_filter(theirs, "@fork"));
        assert!(!matches_filter(&snapshot.nodes[2], "topic"));
    }

    #[test]
    fn a_bookmark_torn_between_two_changes_is_local_on_both() {
        // The bookmark list points a conflicted bookmark at its first
        // candidate only; the conflict names the others.
        let mut snapshot = repo(
            vec![
                node("ahead", &["main"], &["main@origin"]),
                node("other", &["main"], &[]),
            ],
            vec![local("main", "other")],
        );
        snapshot.conflicts.push(ConflictItem {
            id: "bookmark-main".into(),
            kind: ConflictKind::Bookmark,
            summary: String::new(),
            node_id: None,
            paths: vec![],
            more_paths: 0,
            targets: vec!["other".into(), "ahead".into()],
            workspace: None,
        });
        assert_eq!(
            texts(&row_labels(&snapshot, &snapshot.nodes[0])),
            [("main", true, false)]
        );
    }

    #[test]
    fn the_filter_reads_ids_from_their_start_and_titles_and_names_anywhere() {
        let mut row = node("kxyzabcd", &["feature-x"], &[]);
        row.description = "Add the importer".into();
        assert!(matches_filter(&row, ""));
        assert!(matches_filter(&row, "kxy"));
        assert!(!matches_filter(&row, "xyz"));
        assert!(matches_filter(&row, "the imp"));
        assert!(matches_filter(&row, "ture-"));
        assert!(!matches_filter(&row, "master"));
    }

    fn marks(ids: &[&str]) -> Vec<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    #[test]
    fn with_no_marks_the_current_row_is_the_choice() {
        assert!(chosen(None, &[]).is_empty());
        assert_eq!(chosen(Some("trunk"), &[]), ["trunk"]);
        // With marks, they are, in the order they were made; the current
        // row is only where the keys are.
        assert_eq!(chosen(Some("x"), &marks(&["b", "a"])), ["b", "a"]);
    }

    #[test]
    fn the_first_mark_keeps_the_current_row_so_a_choice_only_grows() {
        // Trunk is current; ⌘-click on another row gives both, trunk
        // first.
        let mut picked = Vec::new();
        toggle_mark(Some("trunk"), &mut picked, "search");
        assert_eq!(picked, ["trunk", "search"]);
        // A later mark joins at the end, wherever the current row is.
        toggle_mark(Some("search"), &mut picked, "third");
        assert_eq!(picked, ["trunk", "search", "third"]);

        // Space on the current row itself marks it once.
        let mut picked = Vec::new();
        toggle_mark(Some("trunk"), &mut picked, "trunk");
        assert_eq!(picked, ["trunk"]);

        // With no current row the mark stands alone.
        let mut picked = Vec::new();
        toggle_mark(None, &mut picked, "search");
        assert_eq!(picked, ["search"]);
    }

    #[test]
    fn a_marked_row_is_unmarked_and_the_rest_close_up() {
        let mut picked = marks(&["a", "b", "c"]);
        toggle_mark(Some("c"), &mut picked, "b");
        assert_eq!(picked, ["a", "c"]);
        // Unmarking does not pull the current row in.
        toggle_mark(Some("z"), &mut picked, "a");
        assert_eq!(picked, ["c"]);
        toggle_mark(Some("z"), &mut picked, "c");
        assert!(picked.is_empty());
    }

    #[test]
    fn places_are_read_out_as_words() {
        assert_eq!(ordinal(2), "second");
        assert_eq!(ordinal(3), "third");
        assert_eq!(ordinal(12), "number 12");
    }
}
