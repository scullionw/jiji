//! What the New Merge Change tray offers and says: which changes can be
//! the other parents, what it opens with, the description and the
//! bookmark boxes it fills in, and the lines about what the merge will
//! and will not do. Read from the snapshot, which is a view: the backend,
//! which has the whole repository, has the last word on every rule here.
//! No UI types.

use jiji_core::snapshot::{BookmarkState, ConflictKind, GraphNode, RepoSnapshot};
use jiji_core::BackendError;

use super::inspect::{find_node, is_ancestor};
use super::picker::{bare_name, local_bookmarks_on, row_labels};
use super::text::short_id;

/// A row that stands for a commit rewritten here: a remote bookmark still
/// on the version a change had before it was amended. It goes by its
/// commit id without being one copy of a divergent change, and the
/// backend refuses to build on it.
pub fn is_rewritten_copy(node: &GraphNode) -> bool {
    node.id != node.change_id && !node.is_divergent
}

/// Whether a merge can start from this change. Immutable ones included: a
/// merge rewrites nothing.
pub fn can_merge(node: &GraphNode) -> bool {
    !is_rewritten_copy(node)
}

/// The changes that can be other parents of a merge whose first parent is
/// `first`: every drawn change except the first parent itself, a working
/// copy jj would abandon on leaving it (as a parent it would put a
/// nameless empty commit into the branch), and rows that stand for a
/// rewritten commit.
/// The first parent of a merge started on the selected change: that
/// change, with one exception. A working copy that is empty and
/// undescribed is abandoned by jj on leaving it; as a parent it would put
/// a nameless empty commit into the branch, the branch's bookmark (on its
/// parent) would not be on offer, and the push would be refused. The
/// snapshot says which change such a working copy stands for, by jj's own
/// rule and against the whole repository, and the merge starts there.
pub fn first_parent<'a>(snapshot: &'a RepoSnapshot, selected: &'a GraphNode) -> &'a GraphNode {
    snapshot
        .working_copy_stands_for
        .as_deref()
        .filter(|_| selected.id == snapshot.working_copy)
        .and_then(|parent| find_node(snapshot, parent))
        .unwrap_or(selected)
}

/// What the tray's title says of a first parent that is not the selected
/// change but the one it stood for, as the repository now is: the working
/// copy may have taken edits since, or another change may be the working
/// copy. Nothing where the selected change is not a child of the first
/// parent, which is every tray that took the selected change itself.
pub fn stood_in_note(
    snapshot: &RepoSnapshot,
    first: &GraphNode,
    selected: &GraphNode,
) -> Option<&'static str> {
    if !selected.parents.contains(&first.id) {
        return None;
    }
    Some(if selected.id != snapshot.working_copy {
        "the parent of the selected change"
    } else if snapshot.working_copy_stands_for.as_deref() == Some(first.id.as_str()) {
        "the parent of your empty working copy"
    } else {
        "the parent of your working copy"
    })
}

pub fn merge_candidates<'a>(snapshot: &'a RepoSnapshot, first: &str) -> Vec<&'a GraphNode> {
    let disposable = snapshot
        .working_copy_stands_for
        .as_ref()
        .map(|_| snapshot.working_copy.as_str());
    snapshot
        .nodes
        .iter()
        .filter(|node| {
            node.id != first && Some(node.id.as_str()) != disposable && !is_rewritten_copy(node)
        })
        .collect()
}

/// The row the tray opens on: trunk, when the first parent is behind it,
/// which is the case the action is most often for. Trunk is jj's
/// `trunk()`, not the bookmark marked as trunk, which a stale local one
/// keeps. `None` when trunk is the first parent, is in its history, or is
/// not a row of the list.
pub fn trunk_to_merge(snapshot: &RepoSnapshot, first: &str) -> Option<String> {
    let trunk = snapshot.trunk_target.as_deref()?;
    let listed = merge_candidates(snapshot, first)
        .iter()
        .any(|node| node.id == trunk);
    (listed && !is_ancestor(snapshot, trunk, first)).then(|| trunk.to_owned())
}

/// What a change is called in the tray's own lines: the first name on its
/// row, as jj writes it (`feature-x`, `main@origin`), or its short id.
pub fn parent_name(snapshot: &RepoSnapshot, node: &GraphNode) -> String {
    match row_labels(snapshot, node).into_iter().next() {
        Some(label) => label.text,
        None => short_id(&node.id, 4).to_owned(),
    }
}

/// `parent_name` as a line of the tray marks it up: an id is strong, as
/// ids are in every tray; a bookmark's name is plain.
fn said(snapshot: &RepoSnapshot, node: &GraphNode) -> String {
    match row_labels(snapshot, node).into_iter().next() {
        Some(label) => label.text,
        None => format!("**{}**", short_id(&node.id, 4)),
    }
}

/// The branch a parent is named by in a merge's description, which is
/// read in the pushed history: trunk's name if it is trunk, else its
/// first local bookmark, else a remote bookmark's name without the
/// remote. `None` for a change with no bookmark at all.
pub fn branch_name(snapshot: &RepoSnapshot, node: &GraphNode) -> Option<String> {
    let is_trunk = snapshot.trunk_target.as_deref() == Some(node.id.as_str());
    if is_trunk && !snapshot.trunk_bookmark.is_empty() {
        return Some(snapshot.trunk_bookmark.clone());
    }
    local_bookmarks_on(snapshot, node)
        .first()
        .map(|name| (*name).to_owned())
        .or_else(|| {
            node.remote_bookmarks
                .first()
                .map(|qualified| bare_name(qualified).to_owned())
        })
}

/// "'a'", "'a' and 'b'", "'a', 'b' and 'c'".
fn quoted_list(names: &[String]) -> String {
    let quoted: Vec<String> = names.iter().map(|name| format!("'{name}'")).collect();
    match quoted.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// The description the tray fills in, in the words git and GitHub's
/// "Update branch" use: `Merge branch 'main' into feature-x`. A parent
/// with no bookmark goes by its commit id (a change id means nothing on
/// GitHub); branches are named before commits, as git does; and the
/// " into …" is left off when the first parent has no bookmark. Empty
/// while no other parent is chosen.
pub fn default_description(
    snapshot: &RepoSnapshot,
    first: &GraphNode,
    others: &[&GraphNode],
) -> String {
    if others.is_empty() {
        return String::new();
    }
    let mut branches = Vec::new();
    let mut commits = Vec::new();
    for other in others {
        match branch_name(snapshot, other) {
            Some(name) => branches.push(name),
            None => commits.push(other.commit_id.clone()),
        }
    }
    let group = |one: &str, many: &str, names: &[String]| {
        let noun = if names.len() == 1 { one } else { many };
        format!("{noun} {}", quoted_list(names))
    };
    let mut groups = Vec::new();
    if !branches.is_empty() {
        groups.push(group("branch", "branches", &branches));
    }
    if !commits.is_empty() {
        groups.push(group("commit", "commits", &commits));
    }
    let mut text = format!("Merge {}", groups.join(", "));
    if let Some(into) = branch_name(snapshot, first) {
        text.push_str(&format!(" into {into}"));
    }
    text
}

/// The bookmarks the tray offers to move onto the merge: the local ones
/// on the first parent. Not trunk's own (moving trunk is what Ship does),
/// not a conflicted one, and not one that is only on a remote (tracking
/// it comes first, in Bookmarks).
pub fn movable_bookmarks<'a>(snapshot: &'a RepoSnapshot, first: &str) -> Vec<&'a BookmarkState> {
    snapshot
        .bookmarks
        .iter()
        .filter(|b| b.is_local && !b.is_trunk && b.target == first)
        .filter(|b| {
            !snapshot.conflicts.iter().any(|c| {
                c.kind == ConflictKind::Bookmark
                    && c.id.strip_prefix("bookmark-") == Some(b.name.as_str())
            })
        })
        .collect()
}

/// Whether a bookmark's box starts checked. Only in the "update the
/// branch" case, and only when nothing would be lost by pushing it:
/// trunk is the one other parent, the first parent has just this one
/// bookmark to move, and its remote holds no commit the bookmark lacks.
pub fn moves_by_default(
    snapshot: &RepoSnapshot,
    movable: &[&BookmarkState],
    others: &[&GraphNode],
) -> bool {
    let trunk_alone = match others {
        [only] => snapshot.trunk_target.as_deref() == Some(only.id.as_str()),
        _ => false,
    };
    trunk_alone && matches!(movable, [only] if !only.remote_has_unmerged)
}

/// The warning for a bookmark whose remote holds commits it lacks: a
/// merge made from the local bookmark leaves them out, and pushing it
/// would drop them from the branch. Not said when the merge will hold
/// them after all: one of the chosen parents is that remote position, or
/// has it in its history as far as the snapshot shows.
pub fn unmerged_warning(
    snapshot: &RepoSnapshot,
    bookmark: &BookmarkState,
    others: &[&GraphNode],
) -> Option<String> {
    if !bookmark.remote_has_unmerged {
        return None;
    }
    let remote = bookmark.remote.as_deref()?;
    let qualified = format!("{}@{remote}", bookmark.name);
    let position = snapshot
        .nodes
        .iter()
        .find(|node| node.remote_bookmarks.contains(&qualified));
    let brought_in = position.is_some_and(|position| {
        others
            .iter()
            .any(|other| is_ancestor(snapshot, &position.id, &other.id))
    });
    (!brought_in).then(|| {
        format!(
            "{qualified} has commits that {name} does not. Pushing {name} from this merge \
             would drop them from the branch.",
            name = bookmark.name
        )
    })
}

/// What the tray says about parents that are related, and whether that
/// stops the merge.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Related {
    /// One line per finding; `true` marks a line that is why Create is
    /// off.
    pub lines: Vec<(String, bool)>,
    /// A chosen parent would bring nothing: the backend would refuse.
    pub blocked: bool,
}

/// Parents that are in one another's history, as far as the snapshot
/// shows it.
///
/// A chosen parent that is already in the first parent's history, or in
/// another chosen parent's, brings nothing (git says "Already up to
/// date"): the merge is off until it is unpicked. The first parent being
/// in another's history is allowed, and asked for: a branch with no
/// commits of its own that should still get a merge commit. The line
/// then says what would bring the same files without one.
pub fn related_parents(
    snapshot: &RepoSnapshot,
    first: &GraphNode,
    others: &[&GraphNode],
    movable: &[&BookmarkState],
) -> Related {
    let mut related = Related::default();
    for other in others {
        let holder = std::iter::once(first)
            .chain(others.iter().copied())
            .filter(|held_by| held_by.id != other.id)
            .find(|held_by| is_ancestor(snapshot, &other.id, &held_by.id));
        if let Some(held_by) = holder {
            related.blocked = true;
            related.lines.push((
                format!(
                    "{} is already in {}'s history. There is nothing to merge from it.",
                    said(snapshot, other),
                    said(snapshot, held_by)
                ),
                true,
            ));
        }
    }
    let holds_first = others
        .iter()
        .find(|other| is_ancestor(snapshot, &first.id, &other.id));
    if let Some(other) = holds_first {
        let (first_name, other_name) = (said(snapshot, first), said(snapshot, other));
        let instead = match movable.first() {
            Some(bookmark) => format!("Moving {} to {other_name}", bookmark.name),
            None => format!("Starting a change on {other_name}"),
        };
        related.lines.push((
            format!(
                "{first_name} is already in {other_name}'s history. {instead} would bring \
                 the same files without a merge."
            ),
            false,
        ));
    }
    related
}

/// The line for work in progress that the merge leaves behind: a working
/// copy that is neither disposable nor one of the parents stays in its
/// own change, and its edits leave the files on disk.
///
/// The snapshot names a disposable working copy only where it has one
/// parent to stand for. An empty, undescribed one it does not name (on
/// the root, or a merge itself) may be abandoned all the same, and holds
/// no edits either way: nothing is said of it.
pub fn left_behind(snapshot: &RepoSnapshot, parents: &[&str]) -> Option<String> {
    let working_copy = find_node(snapshot, &snapshot.working_copy)?;
    let holds_nothing = working_copy.is_empty && working_copy.description.trim().is_empty();
    let stays = snapshot.working_copy_stands_for.is_none()
        && !holds_nothing
        && !parents.contains(&working_copy.id.as_str());
    stays.then(|| {
        format!(
            "Your working copy **{}** stays where it is. Its edits go out of the files on \
             disk until you return to it or rebase it onto the merge.",
            short_id(&working_copy.id, 4)
        )
    })
}

/// The word the header and a graph row give a change that changes
/// nothing. With more than one parent that change is a merge nobody had
/// to touch, and "empty" would read as if nothing had happened.
pub fn untouched_tag(node: &GraphNode) -> Option<&'static str> {
    node.is_empty
        .then_some(if node.parent_count > 1 { "merge" } else { "empty" })
}

/// A merge whose parents went together without a conflict. Its own diff
/// is then empty, which to someone coming from git looks as if nothing
/// had happened: the diff pane says what it is instead.
pub fn is_clean_merge(node: &GraphNode) -> bool {
    node.parent_count > 1 && !node.has_conflict
}

/// A merge's first parent, where the view can tell which that is: every
/// parent is drawn, so the first one drawn is the first. Comparing with
/// it shows what the merge brought in.
pub fn drawn_first_parent(node: &GraphNode) -> Option<&str> {
    let all_drawn = node.parents.len() == node.parent_count as usize;
    (all_drawn && node.parent_count > 1).then(|| node.parents[0].as_str())
}

/// A refusal as the tray says it. The backend leads every mutation it
/// refuses with the same words, "Could not apply the change", which name
/// nothing the user did here; the tray says what was not done, and keeps
/// the reason as given. Any other error is said as it came.
pub fn refusal(message: &str) -> String {
    let generic = BackendError::MutationFailed(String::new()).to_string();
    match message.strip_prefix(&generic) {
        Some(reason) => format!("Could not create the merge: {reason}"),
        None => message.to_owned(),
    }
}

/// The line under the list: the parents as they stand, in order, the
/// first parent first. Marked rows can be out of sight behind the filter;
/// this is where they are always named.
pub fn parents_line(snapshot: &RepoSnapshot, first: &GraphNode, others: &[&GraphNode]) -> String {
    std::iter::once(first)
        .chain(others.iter().copied())
        .enumerate()
        .map(|(at, node)| format!("{} {}", at + 1, parent_name(snapshot, node)))
        .collect::<Vec<_>>()
        .join(" · ")
}

/// What the tray says the merge does, under its fields: what stops it or
/// deserves a second look first, then what always holds, then what this
/// choice adds. `true` marks a line in the warning tone.
pub fn consequences(
    snapshot: &RepoSnapshot,
    first: &GraphNode,
    others: &[&GraphNode],
    moving: &[&BookmarkState],
    movable: &[&BookmarkState],
    described: bool,
) -> Vec<(String, bool)> {
    let mut lines = related_parents(snapshot, first, others, movable).lines;
    for bookmark in movable {
        lines.extend(unmerged_warning(snapshot, bookmark, others).map(|line| (line, true)));
    }
    lines.push(("Nothing is rewritten.".into(), false));
    lines.push((
        "A clean merge gets a new empty working copy on top of it. Where both sides changed \
         the same lines, the merge holds the conflict and becomes the working copy, to \
         resolve there."
            .into(),
        false,
    ));
    let names: Vec<String> = moving.iter().map(|b| b.name.clone()).collect();
    lines.push((
        match names.as_slice() {
            [] => "One operation: Undo removes the merge.".into(),
            [one] => format!("One operation: Undo removes the merge and puts {one} back."),
            [rest @ .., last] => format!(
                "One operation: Undo removes the merge and puts {} and {last} back.",
                rest.join(", ")
            ),
        },
        false,
    ));
    let mut parents: Vec<&str> = vec![first.id.as_str()];
    parents.extend(others.iter().map(|other| other.id.as_str()));
    lines.extend(left_behind(snapshot, &parents).map(|line| (line, false)));
    if parents.len() >= 3 {
        lines.push((
            "A file can end up with more than two sides in conflict. Jiji shows such a \
             conflict but cannot resolve it here; it is fixed in an editor."
                .into(),
            false,
        ));
    }
    if !described {
        lines.push(("An undescribed change cannot be pushed.".into(), false));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiji_core::snapshot::{ConflictItem, NodeKind, SyncState};

    fn node(id: &str, kind: NodeKind, parents: &[&str]) -> GraphNode {
        GraphNode {
            id: id.into(),
            change_id: id.into(),
            commit_id: format!("c0{id}"),
            description: format!("change {id}"),
            author: "test".into(),
            timestamp: "2026-06-10T12:00:00Z".into(),
            kind,
            parents: parents.iter().map(|p| (*p).to_owned()).collect(),
            elided_parents: vec![],
            bookmarks: vec![],
            tags: vec![],
            is_empty: false,
            has_conflict: false,
            is_divergent: false,
            held: false,
            old_copies_held: false,
            remote_bookmarks: vec![],
            parent_count: parents.len().max(1) as u32,
        }
    }

    fn named(mut node: GraphNode, local: &[&str], remote: &[&str]) -> GraphNode {
        node.bookmarks = local.iter().map(|b| (*b).to_owned()).collect();
        node.remote_bookmarks = remote.iter().map(|b| (*b).to_owned()).collect();
        node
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

    fn tracked(name: &str, target: &str) -> BookmarkState {
        BookmarkState {
            remote: Some("origin".into()),
            sync: SyncState::Synced,
            tracked: true,
            ..local(name, target)
        }
    }

    /// ```text
    /// wc ── tip (feature-x) ── mid ── base ── old (master, stale)
    ///                  side (search) ──┘
    ///                 trunk (master@origin) ── base
    /// ```
    /// `feature-x` and `search` left trunk at `base`; trunk has moved on
    /// to `trunk`, and the local `master` is two behind, on `old`.
    fn repo() -> RepoSnapshot {
        let nodes = vec![
            node("wc", NodeKind::WorkingCopy, &["tip"]),
            named(node("tip", NodeKind::Mutable, &["mid"]), &["feature-x"], &["feature-x@origin"]),
            node("mid", NodeKind::Mutable, &["base"]),
            named(node("side", NodeKind::Mutable, &["base"]), &["search"], &[]),
            named(
                node("trunk", NodeKind::Immutable, &["base"]),
                &["master"],
                &["master@origin"],
            ),
            node("base", NodeKind::Immutable, &["old"]),
            named(node("old", NodeKind::Immutable, &[]), &["master"], &[]),
        ];
        let mut master = tracked("master", "old");
        master.is_trunk = true;
        master.sync = SyncState::Behind;
        RepoSnapshot {
            nodes,
            bookmarks: vec![tracked("feature-x", "tip"), master, local("search", "side")],
            workstreams: vec![],
            conflicts: vec![],
            trunk_bookmark: "master".into(),
            trunk_target: Some("trunk".into()),
            working_copy: "wc".into(),
            working_copy_stands_for: None,
            ..jiji_core::mock::mock_snapshot(std::path::Path::new("/repo"))
        }
    }

    fn at<'a>(snapshot: &'a RepoSnapshot, id: &str) -> &'a GraphNode {
        find_node(snapshot, id).unwrap()
    }

    fn ids(nodes: Vec<&GraphNode>) -> Vec<&str> {
        nodes.into_iter().map(|node| node.id.as_str()).collect()
    }

    #[test]
    fn the_list_leaves_out_the_first_parent_a_disposable_working_copy_and_rewritten_rows() {
        let mut snapshot = repo();
        // A remote bookmark still on the version `mid` had before an
        // amend: drawn, under its commit id.
        let mut stale = node("c0ffee00", NodeKind::Mutable, &["base"]);
        stale.change_id = "mid".into();
        snapshot.nodes.push(stale);
        assert!(!can_merge(at(&snapshot, "c0ffee00")));
        // One copy of a divergent change goes by its commit id too, and
        // is a commit like any other.
        let mut copy = node("d1ce0000", NodeKind::Mutable, &["base"]);
        copy.change_id = "dvrg".into();
        copy.is_divergent = true;
        snapshot.nodes.push(copy);
        assert!(can_merge(at(&snapshot, "d1ce0000")));
        assert!(can_merge(at(&snapshot, "trunk")), "immutable changes too");

        assert_eq!(
            ids(merge_candidates(&snapshot, "tip")),
            ["wc", "mid", "side", "trunk", "base", "old", "d1ce0000"]
        );
        // The working copy is empty and undescribed: not a parent to pick.
        snapshot.working_copy_stands_for = Some("tip".into());
        assert_eq!(
            ids(merge_candidates(&snapshot, "tip")),
            ["mid", "side", "trunk", "base", "old", "d1ce0000"]
        );
    }

    #[test]
    fn the_tray_opens_on_trunk_only_for_a_first_parent_that_is_behind_it() {
        let snapshot = repo();
        // Behind: trunk is jj's trunk(), not the stale local bookmark.
        assert_eq!(trunk_to_merge(&snapshot, "tip").as_deref(), Some("trunk"));
        assert_eq!(trunk_to_merge(&snapshot, "old").as_deref(), Some("trunk"));
        // Trunk itself, and a change that has trunk under it.
        assert_eq!(trunk_to_merge(&snapshot, "trunk"), None);
        let mut ahead = repo();
        ahead
            .nodes
            .insert(0, node("onit", NodeKind::Mutable, &["trunk"]));
        assert_eq!(trunk_to_merge(&ahead, "onit"), None);
        // No trunk, or one the view does not draw.
        let mut none = repo();
        none.trunk_target = None;
        assert_eq!(trunk_to_merge(&none, "tip"), None);
        none.trunk_target = Some("elsewhere".into());
        assert_eq!(trunk_to_merge(&none, "tip"), None);
    }

    #[test]
    fn the_description_names_branches_as_github_reads_them() {
        let snapshot = repo();
        let describe = |first: &str, others: &[&str]| {
            let others: Vec<&GraphNode> = others.iter().map(|id| at(&snapshot, id)).collect();
            default_description(&snapshot, at(&snapshot, first), &others)
        };
        // A remote bookmark goes by the branch's name: trunk's commit is
        // `master` to whoever reads the pushed history.
        assert_eq!(describe("tip", &["trunk"]), "Merge branch 'master' into feature-x");
        // A local bookmark.
        assert_eq!(describe("tip", &["side"]), "Merge branch 'search' into feature-x");
        // A bare commit, by its commit id.
        assert_eq!(describe("tip", &["mid"]), "Merge commit 'c0mid' into feature-x");
        // A first parent without a bookmark: nothing to merge "into".
        assert_eq!(describe("mid", &["trunk"]), "Merge branch 'master'");
        // Several, branches before commits.
        assert_eq!(
            describe("tip", &["trunk", "side"]),
            "Merge branches 'master' and 'search' into feature-x"
        );
        assert_eq!(
            describe("tip", &["mid", "trunk", "base", "side"]),
            "Merge branches 'master' and 'search', commits 'c0mid' and 'c0base' into feature-x"
        );
        // Nothing chosen yet: nothing to say.
        assert_eq!(describe("tip", &[]), "");
    }

    #[test]
    fn a_branch_is_named_by_trunk_then_a_local_bookmark_then_a_remotes() {
        let mut snapshot = repo();
        let name = |snapshot: &RepoSnapshot, id: &str| branch_name(snapshot, at(snapshot, id));
        assert_eq!(name(&snapshot, "trunk").as_deref(), Some("master"));
        assert_eq!(name(&snapshot, "tip").as_deref(), Some("feature-x"));
        assert_eq!(name(&snapshot, "mid"), None);
        // Only on a remote: the name without the remote.
        snapshot.nodes[2].remote_bookmarks = vec!["alice/topic@origin".into()];
        assert_eq!(name(&snapshot, "mid").as_deref(), Some("alice/topic"));
        // In the tray's own lines a change keeps jj's name for it.
        let said = |id: &str| parent_name(&snapshot, at(&snapshot, id));
        assert_eq!(said("trunk"), "master@origin");
        assert_eq!(said("old"), "master");
        assert_eq!(said("mid"), "alice/topic@origin");
        assert_eq!(said("base"), "base");
    }

    #[test]
    fn a_box_is_offered_for_each_local_bookmark_but_trunks_or_a_torn_one() {
        let mut snapshot = repo();
        snapshot.bookmarks.push(local("second", "tip"));
        snapshot.bookmarks.push(local("torn", "tip"));
        // Only on the remote: no box until it is tracked.
        snapshot.bookmarks.push(BookmarkState {
            is_local: false,
            sync: SyncState::RemoteOnly,
            ..tracked("theirs", "tip")
        });
        snapshot.conflicts.push(ConflictItem {
            id: "bookmark-torn".into(),
            kind: ConflictKind::Bookmark,
            summary: String::new(),
            node_id: None,
            paths: vec![],
            more_paths: 0,
            targets: vec!["tip".into(), "side".into()],
            workspace: None,
        });
        let names = |first: &str| -> Vec<String> {
            movable_bookmarks(&snapshot, first)
                .iter()
                .map(|b| b.name.clone())
                .collect()
        };
        assert_eq!(names("tip"), ["feature-x", "second"]);
        // Trunk's own bookmark is not one to move from here.
        assert!(names("old").is_empty());
        assert!(names("mid").is_empty());
    }

    #[test]
    fn the_box_starts_checked_only_when_updating_one_branch_from_trunk_loses_nothing() {
        let snapshot = repo();
        let checked = |snapshot: &RepoSnapshot, first: &str, others: &[&str]| {
            let others: Vec<&GraphNode> = others.iter().map(|id| at(snapshot, id)).collect();
            moves_by_default(snapshot, &movable_bookmarks(snapshot, first), &others)
        };
        assert!(checked(&snapshot, "tip", &["trunk"]));
        // Another parent than trunk, more than trunk, or none yet.
        assert!(!checked(&snapshot, "tip", &["side"]));
        assert!(!checked(&snapshot, "tip", &["trunk", "side"]));
        assert!(!checked(&snapshot, "tip", &[]));
        // The stale local trunk is not trunk.
        assert!(!checked(&snapshot, "tip", &["old"]));
        // Two bookmarks to move: which one is meant is not ours to guess.
        let mut two = repo();
        two.bookmarks.push(local("second", "tip"));
        assert!(!checked(&two, "tip", &["trunk"]));
        // The remote holds a commit the bookmark lacks.
        let mut unmerged = repo();
        unmerged.bookmarks[0].remote_has_unmerged = true;
        assert!(!checked(&unmerged, "tip", &["trunk"]));
        // Nothing to move at all.
        assert!(!checked(&snapshot, "mid", &["trunk"]));
    }

    #[test]
    fn the_remotes_commits_are_warned_of_unless_a_parent_brings_them() {
        let mut snapshot = repo();
        // A teammate's commit on the branch, fetched; the local bookmark
        // was moved back under it.
        snapshot.nodes[1].remote_bookmarks.clear();
        let theirs = named(node("theirs", NodeKind::Mutable, &["tip"]), &[], &["feature-x@origin"]);
        snapshot.nodes.insert(0, theirs);
        snapshot
            .nodes
            .insert(0, node("ontop", NodeKind::Mutable, &["theirs"]));
        snapshot.bookmarks[0].remote_has_unmerged = true;
        snapshot.bookmarks[0].sync = SyncState::Behind;
        let warned = |snapshot: &RepoSnapshot, others: &[&str]| {
            let others: Vec<&GraphNode> = others.iter().map(|id| at(snapshot, id)).collect();
            unmerged_warning(snapshot, &snapshot.bookmarks[0], &others)
        };
        assert_eq!(
            warned(&snapshot, &["trunk"]).as_deref(),
            Some(
                "feature-x@origin has commits that feature-x does not. Pushing feature-x \
                 from this merge would drop them from the branch."
            )
        );
        // The remote position is itself a parent, or is under one.
        assert_eq!(warned(&snapshot, &["trunk", "theirs"]), None);
        assert_eq!(warned(&snapshot, &["ontop"]), None);
        // A lens that does not draw their commit: the flag still speaks.
        snapshot.nodes.retain(|n| n.id != "theirs" && n.id != "ontop");
        assert!(warned(&snapshot, &["trunk"]).is_some());
        // Nothing unmerged, nothing said.
        snapshot.bookmarks[0].remote_has_unmerged = false;
        assert_eq!(warned(&snapshot, &["trunk"]), None);
    }

    #[test]
    fn a_parent_that_brings_nothing_stops_the_merge_and_says_why() {
        let snapshot = repo();
        let related = |first: &str, others: &[&str]| {
            let others: Vec<&GraphNode> = others.iter().map(|id| at(&snapshot, id)).collect();
            related_parents(
                &snapshot,
                at(&snapshot, first),
                &others,
                &movable_bookmarks(&snapshot, first),
            )
        };
        // Unrelated parents: nothing to say.
        assert_eq!(related("tip", &["trunk", "side"]), Related::default());

        // Already in the first parent's history.
        let stale = related("tip", &["old"]);
        assert!(stale.blocked);
        assert_eq!(
            stale.lines,
            [(
                "master is already in feature-x's history. There is nothing to merge from it."
                    .to_owned(),
                true
            )]
        );
        // Already in another chosen parent's, though not in the first's.
        // An unnamed change is said by its id.
        let twice = related("side", &["tip", "mid"]);
        assert!(twice.blocked);
        assert_eq!(
            twice.lines,
            [(
                "**mid** is already in feature-x's history. There is nothing to merge from it."
                    .to_owned(),
                true
            )]
        );
        // Each parent that brings nothing has its line.
        let both = related("tip", &["trunk", "old", "mid"]);
        assert!(both.blocked);
        assert_eq!(both.lines.len(), 2);
        assert!(both.lines.iter().all(|(_, stops)| *stops));
    }

    #[test]
    fn a_first_parent_that_another_holds_is_merged_and_told_what_else_would_do() {
        let mut snapshot = repo();
        // A branch with no commits of its own, behind trunk.
        snapshot.bookmarks.push(local("stale-branch", "base"));
        snapshot.nodes[5].bookmarks = vec!["stale-branch".into()];
        let related = |snapshot: &RepoSnapshot, first: &str| {
            related_parents(
                snapshot,
                at(snapshot, first),
                &[at(snapshot, "trunk")],
                &movable_bookmarks(snapshot, first),
            )
        };
        let with_bookmark = related(&snapshot, "base");
        assert!(!with_bookmark.blocked);
        assert_eq!(
            with_bookmark.lines,
            [(
                "stale-branch is already in master@origin's history. Moving stale-branch to \
                 master@origin would bring the same files without a merge."
                    .to_owned(),
                false
            )]
        );
        // No bookmark to move: starting a change there is the other way.
        snapshot.bookmarks.pop();
        snapshot.nodes[5].bookmarks.clear();
        let bare = related(&snapshot, "base");
        assert!(!bare.blocked);
        assert_eq!(
            bare.lines,
            [(
                "**base** is already in master@origin's history. Starting a change on \
                 master@origin would bring the same files without a merge."
                    .to_owned(),
                false
            )]
        );
    }

    #[test]
    fn work_in_progress_that_is_not_a_parent_is_told_it_stays_behind() {
        let mut snapshot = repo();
        let line = |snapshot: &RepoSnapshot, parents: &[&str]| left_behind(snapshot, parents);
        assert_eq!(
            line(&snapshot, &["tip", "trunk"]).as_deref(),
            Some(
                "Your working copy **wc** stays where it is. Its edits go out of the files \
                 on disk until you return to it or rebase it onto the merge."
            )
        );
        // It is one of the parents: it is under the merge.
        assert_eq!(line(&snapshot, &["wc", "trunk"]), None);
        // It is disposable: jj abandons it, there is nothing to leave.
        snapshot.working_copy_stands_for = Some("tip".into());
        assert_eq!(line(&snapshot, &["tip", "trunk"]), None);
        // Empty and undescribed where the snapshot names no change it
        // stands for (it sits on the root, or is a merge): it holds no
        // edits, and jj may abandon it. Nothing is said.
        snapshot.working_copy_stands_for = None;
        snapshot.nodes[0].is_empty = true;
        snapshot.nodes[0].description = String::new();
        assert_eq!(line(&snapshot, &["tip", "trunk"]), None);
        // Described, it is a change that stays.
        snapshot.nodes[0].description = "wip".into();
        assert!(line(&snapshot, &["tip", "trunk"]).is_some());
    }

    #[test]
    fn a_change_that_changes_nothing_is_tagged_empty_or_with_several_parents_a_merge() {
        let mut one = node("a", NodeKind::Mutable, &["p"]);
        assert_eq!(untouched_tag(&one), None);
        one.is_empty = true;
        assert_eq!(untouched_tag(&one), Some("empty"));
        let mut merge = node("m", NodeKind::Mutable, &["p", "q"]);
        // A merge that was edited is tagged no more than any other change.
        assert_eq!(untouched_tag(&merge), None);
        merge.is_empty = true;
        assert_eq!(untouched_tag(&merge), Some("merge"));
        // One of its parents is out of the view: still a merge.
        merge.parents.pop();
        assert_eq!(untouched_tag(&merge), Some("merge"));
    }

    #[test]
    fn a_clean_merge_has_several_parents_and_no_conflict() {
        let mut merge = node("m", NodeKind::Mutable, &["p", "q"]);
        assert!(is_clean_merge(&merge));
        merge.has_conflict = true;
        assert!(!is_clean_merge(&merge));
        assert!(!is_clean_merge(&node("a", NodeKind::Mutable, &["p"])));
    }

    #[test]
    fn the_first_parent_is_known_only_when_every_parent_is_drawn() {
        let mut merge = node("m", NodeKind::Mutable, &["p", "q"]);
        assert_eq!(drawn_first_parent(&merge), Some("p"));
        // Three parents, two of them drawn: the first drawn may be the
        // second.
        merge.parent_count = 3;
        assert_eq!(drawn_first_parent(&merge), None);
        // Not a merge: there is nothing to compare that the diff does not
        // already show.
        assert_eq!(drawn_first_parent(&node("a", NodeKind::Mutable, &["p"])), None);
    }

    #[test]
    fn a_refusal_says_the_merge_was_not_made_and_keeps_the_reason() {
        let moved = BackendError::MutationFailed("feature-x is no longer on kxyz".into());
        assert_eq!(moved.to_string(), "Could not apply the change: feature-x is no longer on kxyz");
        assert_eq!(
            refusal(&moved.to_string()),
            "Could not create the merge: feature-x is no longer on kxyz"
        );
        // An error with words of its own is said as it came.
        let gone = BackendError::ChangeMissing("kxyz".into());
        assert_eq!(refusal(&gone.to_string()), "Change kxyz is not in the repository anymore");
    }

    #[test]
    fn a_disposable_working_copy_stands_for_its_parent_as_the_first_parent() {
        let mut snapshot = repo();
        let first = |snapshot: &RepoSnapshot, selected: &str| {
            first_parent(snapshot, at(snapshot, selected)).id.clone()
        };
        // Work in progress is a change like any other.
        assert_eq!(first(&snapshot, "wc"), "wc");
        assert_eq!(first(&snapshot, "tip"), "tip");
        assert_eq!(
            stood_in_note(&snapshot, at(&snapshot, "tip"), at(&snapshot, "wc")),
            Some("the parent of your working copy")
        );

        // Empty and undescribed, by jj's rule: the merge starts from the
        // change it stands for, and only when it is the one selected.
        snapshot.working_copy_stands_for = Some("tip".into());
        assert_eq!(first(&snapshot, "wc"), "tip");
        assert_eq!(first(&snapshot, "mid"), "mid");
        assert_eq!(
            stood_in_note(&snapshot, at(&snapshot, "tip"), at(&snapshot, "wc")),
            Some("the parent of your empty working copy")
        );
        // A parent the view does not draw cannot head the tray.
        snapshot.working_copy_stands_for = Some("elsewhere".into());
        assert_eq!(first(&snapshot, "wc"), "wc");

        // The working copy moved on while the tray was open: the selected
        // change is what the note can still speak of, while it is a child.
        snapshot.working_copy_stands_for = None;
        snapshot.working_copy = "side".into();
        assert_eq!(
            stood_in_note(&snapshot, at(&snapshot, "tip"), at(&snapshot, "wc")),
            Some("the parent of the selected change")
        );
        assert_eq!(
            stood_in_note(&snapshot, at(&snapshot, "trunk"), at(&snapshot, "wc")),
            None
        );
    }

    #[test]
    fn the_parents_line_and_the_consequences_follow_the_choice() {
        let mut snapshot = repo();
        snapshot.working_copy_stands_for = Some("tip".into());
        let first = at(&snapshot, "tip");
        let movable = movable_bookmarks(&snapshot, "tip");
        assert_eq!(parents_line(&snapshot, first, &[]), "1 feature-x");
        let two = [at(&snapshot, "trunk")];
        assert_eq!(parents_line(&snapshot, first, &two), "1 feature-x · 2 master@origin");
        let three = [at(&snapshot, "trunk"), at(&snapshot, "side")];
        assert_eq!(
            parents_line(&snapshot, first, &three),
            "1 feature-x · 2 master@origin · 3 search"
        );

        // Two parents, the bookmark moving, a description: what always
        // holds.
        let texts = |lines: Vec<(String, bool)>| -> Vec<String> {
            lines.into_iter().map(|(text, _)| text).collect()
        };
        let plain = texts(consequences(&snapshot, first, &two, &movable, &movable, true));
        assert_eq!(plain.len(), 3);
        assert_eq!(plain[0], "Nothing is rewritten.");
        assert!(plain[1].starts_with("A clean merge gets a new empty working copy"));
        assert_eq!(
            plain[2],
            "One operation: Undo removes the merge and puts feature-x back."
        );
        // No bookmark moving, no description, a third parent.
        let more = texts(consequences(&snapshot, first, &three, &[], &movable, false));
        assert_eq!(more[2], "One operation: Undo removes the merge.");
        assert!(more[3].starts_with("A file can end up with more than two sides in conflict."));
        assert_eq!(more[4], "An undescribed change cannot be pushed.");
        assert_eq!(more.len(), 5);
        // What stops the merge leads, in the warning tone.
        let blocked = consequences(&snapshot, first, &[at(&snapshot, "old")], &[], &movable, true);
        assert!(blocked[0].1 && blocked[0].0.contains("nothing to merge from it"));
        assert!(blocked[1..].iter().all(|(_, warn)| !warn));
    }
}
