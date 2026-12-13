//! Shared stack fixtures. Individual tests supply the topology and PR state.

use crate::land::Mergeable;
use crate::{
    ChecksRollup, ForgeProvider, ForgeRepo, MergeStateStatus, PrLandState, PrState, PrStateReport,
    PrSummary, RepoPrState, ReviewDecision,
};
use jiji_core::snapshot::{BookmarkState, GraphNode, NodeKind, RepoSnapshot, SyncState};

pub fn node(
    id: &str,
    description: &str,
    kind: NodeKind,
    parents: &[&str],
    bookmarks: &[&str],
) -> GraphNode {
    GraphNode {
        id: id.into(),
        change_id: id.into(),
        commit_id: format!("c{id}"),
        description: description.into(),
        author: "Test <t@example.com>".into(),
        timestamp: "2026-07-01T12:00:00Z".into(),
        kind,
        parents: parents.iter().map(|p| p.to_string()).collect(),
        elided_parents: vec![],
        bookmarks: bookmarks.iter().map(|b| b.to_string()).collect(),
        tags: Vec::new(),
        is_empty: false,
        has_conflict: false,
        is_divergent: false,
        held: false,
        old_copies_held: false,
        remote_bookmarks: vec![],
        parent_count: parents.len() as u32,
    }
}

pub fn bookmark(name: &str, target: &str, sync: SyncState, is_trunk: bool) -> BookmarkState {
    BookmarkState {
        name: name.into(),
        target: target.into(),
        remote: (sync != SyncState::LocalOnly).then(|| "origin".into()),
        sync,
        is_trunk,
        is_local: true,
        tracked: sync != SyncState::LocalOnly,
        is_merged: false,
        target_description: String::new(),
        target_author: String::new(),
        target_timestamp: String::new(),
        remote_has_unmerged: false,
    }
}

pub fn snapshot(nodes: Vec<GraphNode>, bookmarks: Vec<BookmarkState>) -> RepoSnapshot {
    RepoSnapshot {
        repo_path: "/tmp/repo".into(),
        repo_name: "repo".into(),
        backend: "test".into(),
        view: jiji_core::snapshot::SnapshotView::default(),
        truncated: false,
        trunk_bookmark: "main".into(),
        working_copy: nodes.first().map(|n| n.id.clone()).unwrap_or_default(),
        workspaces: vec![],
        workstreams: vec![],
        nodes,
        bookmarks,
        gerrit: None,
        git_remotes: vec![jiji_core::snapshot::GitRemote::new(
            "origin",
            "https://github.com/o/r",
        )],
        conflicts: vec![],
        operations: vec![],
        resolve_tool: None,
        taken_over: Vec::new(),
        trunk_target: None,
        working_copy_stands_for: None,
    }
}

pub fn open_pr(number: u64, head: &str, base: &str) -> PrSummary {
    PrSummary {
        number,
        title: format!("PR {number}"),
        url: format!("https://github.com/o/r/pull/{number}"),
        state: PrState::Open,
        is_draft: false,
        head_branch: head.into(),
        head_commit: "ca2feedface".into(),
        head_owner: Some("o".into()),
        base_branch: base.into(),
        body: None,
        review: ReviewDecision::None,
        checks: ChecksRollup::None,
        merge_commit: None,
        stack: None,
        author: None,
    }
}

pub fn merged_pr(number: u64, head: &str) -> PrSummary {
    PrSummary {
        state: PrState::Merged,
        merge_commit: Some(format!("landed{number}")),
        ..open_pr(number, head, "main")
    }
}

pub fn pr_state(prs: Vec<PrSummary>, truncated: bool) -> RepoPrState {
    RepoPrState::new(PrStateReport { prs, truncated }, "o")
}

pub fn forge_repo() -> ForgeRepo {
    ForgeRepo {
        provider: ForgeProvider::GitHub,
        remote: "origin".into(),
        host: "github.com".into(),
        owner: "o".into(),
        name: "r".into(),
    }
}

pub fn ready_state() -> PrLandState {
    PrLandState {
        node_id: "NODE1".into(),
        state: PrState::Open,
        is_draft: false,
        mergeable: Mergeable::Mergeable,
        merge_state: MergeStateStatus::Unknown,
        review: ReviewDecision::Approved,
        checks: ChecksRollup::Passing,
        base_branch: "main".into(),
        head_commit: "ca2feedface".into(),
        merge_commit: None,
        stack: None,
        auto_merge_enabled: false,
        in_merge_queue: false,
        auto_merge_allowed: true,
        queue_on_base: false,
        queue_method: None,
        allows_squash: true,
        allows_merge: true,
        allows_rebase: true,
    }
}

/// Insert a teammate's untracked branch between trunk and our stack.
pub fn on_their_branch(snap: &mut RepoSnapshot) {
    let mut branch = snap.bookmarks.iter().find(|b| b.is_trunk).unwrap().clone();
    let mut node = snap
        .nodes
        .iter()
        .find(|n| n.id == branch.target)
        .unwrap()
        .clone();
    let trunk = node.id.clone();
    node.id = "their-tip".into();
    node.commit_id = "feedface".into();
    node.change_id = node.id.clone();
    node.bookmarks.clear();
    node.remote_bookmarks = vec!["kim/doc@origin".into()];
    node.parents = vec![trunk.clone()];
    node.parent_count = 1;
    branch.name = "kim/doc".into();
    branch.is_local = false;
    branch.is_trunk = false;
    branch.tracked = false;
    branch.target = node.id.clone();
    branch.sync = SyncState::RemoteOnly;
    for parent in snap.nodes.iter_mut().flat_map(|n| &mut n.parents) {
        if parent == &trunk {
            *parent = node.id.clone();
        }
    }
    snap.nodes.push(node);
    snap.bookmarks.push(branch);
}
