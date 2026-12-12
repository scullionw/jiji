use jiji_core::snapshot::{RepoSnapshot, SyncState};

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
