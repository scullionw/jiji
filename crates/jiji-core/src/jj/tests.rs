use base64::Engine as _;
use jj_lib::backend::{CopyId, TreeValue};
use jj_lib::config::{ConfigLayer, ConfigSource, StackedConfig};
use jj_lib::merged_tree::MergedTree;
use jj_lib::merged_tree_builder::MergedTreeBuilder;
use jj_lib::op_store::RefTarget;
use jj_lib::ref_name::WorkspaceName;
use jj_lib::repo_path::RepoPathBuf;
use jj_lib::settings::UserSettings;
use jj_lib::store::Store;
use jj_lib::transaction::Transaction;
use std::path::PathBuf;

use super::*;

mod bisection;
mod checkout;
mod concurrent_refresh;
mod convergence;
mod diff_session;
#[cfg(unix)]
mod formatting;
mod inspection;
mod review;
mod siblings;
mod tags;

/// A backend that ignores this machine's `~/.config/jj`, so tests only
/// see jj-lib defaults, Jiji's default aliases, and per-repo config.
fn test_backend() -> JjBackend {
    JjBackend::with_user_config(UserConfigSource::None)
}

/// Writes repo-scoped config the legacy way (`.jj/repo/config.toml`),
/// which the loader resolves without consulting platform directories.
fn write_repo_config(root: &Path, text: &str) {
    std::fs::write(root.join(".jj/repo/config.toml"), text).unwrap();
}

fn test_settings() -> UserSettings {
    let mut config = StackedConfig::with_defaults();
    config.add_layer(
        ConfigLayer::parse(
            ConfigSource::User,
            "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
             operation.username = \"test-user\"\noperation.hostname = \"test-host\"\n",
        )
        .unwrap(),
    );
    UserSettings::from_config_and_home_dir(config, None).unwrap()
}

/// The workspace every test repository starts with.
const DEFAULT: &WorkspaceName = WorkspaceName::DEFAULT;

/// `Workspace::load`, which jj-lib 0.46 split into a loader factory and
/// a loader.
fn load_workspace(
    settings: &UserSettings,
    root: &Path,
    store_factories: &jj_lib::store_factories::StoreFactories,
    working_copy_factories: &jj_lib::workspace::WorkingCopyFactories,
) -> Result<Workspace, jj_lib::workspace::WorkspaceLoadError> {
    DefaultWorkspaceLoaderFactory
        .create(root)
        .and_then(|loader| loader.load(settings, store_factories, working_copy_factories))
}

fn write_commit(tx: &mut Transaction, parents: Vec<CommitId>, description: &str) -> Commit {
    let tree = tx.repo_mut().store().empty_merged_tree();
    write_commit_with_tree(tx, parents, description, tree)
}

fn write_commit_with_tree(
    tx: &mut Transaction,
    parents: Vec<CommitId>,
    description: &str,
    tree: MergedTree,
) -> Commit {
    let builder = tx.repo_mut().new_commit(parents, tree).set_description(description);
    pollster::block_on(builder.write()).unwrap()
}

/// A resolved tree containing exactly `files` (path, contents).
fn file_tree<T: AsRef<[u8]>>(store: &Arc<Store>, files: &[(&str, T)]) -> MergedTree {
    let mut builder = MergedTreeBuilder::new(store.empty_merged_tree());
    for (path, contents) in files {
        let repo_path = RepoPathBuf::from_internal_string(*path).unwrap();
        let mut reader = contents.as_ref();
        let id = pollster::block_on(store.write_file(&repo_path, &mut reader)).unwrap();
        builder.set_or_remove(
            repo_path,
            Some(TreeValue::File {
                id,
                executable: false,
                copy_id: CopyId::placeholder(),
            }),
        );
    }
    pollster::block_on(builder.write_tree()).unwrap()
}

/// root ── trunk(main) ── feature(feature-a) ── wc (undescribed, edited)
///     └── side (anonymous head, behind trunk by one)
fn build_test_repo(root: &Path) {
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, root, DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let mut tx = repo.start_transaction();

    let trunk = write_commit(&mut tx, vec![root_commit_id.clone()], "release: cut 1.0");
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(trunk.id().clone()));

    let feature = write_commit(&mut tx, vec![trunk.id().clone()], "feat: first change");
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("feature-a"),
        RefTarget::normal(feature.id().clone()),
    );

    let wc = write_commit(&mut tx, vec![feature.id().clone()], "");
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();

    write_commit(&mut tx, vec![root_commit_id], "wip: side experiment");

    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up test stack")).unwrap();
}

#[test]
fn open_rejects_non_jj_directories() {
    let dir = tempfile::tempdir().unwrap();
    let err = test_backend().open(dir.path()).unwrap_err();
    assert!(matches!(err, BackendError::NotAJjRepo(_)));
}

#[test]
fn configured_trunk_drives_snapshot_and_publish_destination() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let (_, repo) = backend.load_repo_at_head(dir.path()).unwrap();
    let main = repo.view().get_local_bookmark(RefName::new("main")).clone();
    let mut tx = repo.start_transaction();
    // Even when both names point at the same commit, the configured
    // develop name is the destination, not the conventional main.
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("develop"), main);
    pollster::block_on(tx.commit("add develop")).unwrap();
    write_repo_config(dir.path(), "[revset-aliases]\n 'trunk()' = 'develop'\n");
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(snapshot.trunk_bookmark, "develop");
    assert!(snapshot
        .bookmarks
        .iter()
        .any(|b| b.name == "develop" && b.is_trunk));
    assert!(!snapshot
        .bookmarks
        .iter()
        .any(|b| b.name == "main" && b.is_trunk));
    write_repo_config(
        dir.path(),
        "[revset-aliases]\n 'trunk()' = 'latest(bookmarks(exact:\"develop\"))'\n",
    );
    assert_eq!(backend.open(dir.path()).unwrap().trunk_bookmark, "develop");

    // A different tip must also drive the immutability boundary.
    let (_, repo) = backend.load_repo_at_head(dir.path()).unwrap();
    let feature = repo
        .view()
        .get_local_bookmark(RefName::new("feature-a"))
        .clone();
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("develop"), feature);
    pollster::block_on(tx.commit("advance develop")).unwrap();
    let snapshot = backend.open(dir.path()).unwrap();
    let develop = snapshot.bookmarks.iter().find(|b| b.is_trunk).unwrap();
    assert_eq!(develop.name, "develop");
    assert_eq!(
        snapshot
            .nodes
            .iter()
            .find(|n| n.id == develop.target)
            .unwrap()
            .kind,
        NodeKind::Immutable
    );
}

#[test]
fn trunk_alias_errors_never_fall_back_to_main() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    write_repo_config(
        dir.path(),
        "[revset-aliases]\n 'trunk()' = 'unknown-branch'\n",
    );
    assert!(matches!(
        test_backend().open(dir.path()),
        Err(BackendError::ConfigInvalid(_))
    ));
}

#[test]
fn open_builds_snapshot_from_real_repo() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());

    let snapshot = test_backend().open(dir.path()).unwrap();

    assert_eq!(snapshot.backend, "jj-lib");
    assert_eq!(snapshot.trunk_bookmark, "main");
    assert!(!snapshot.working_copy.is_empty());

    // The working copy renders as an empty, undescribed draft node.
    let wc_node = snapshot
        .nodes
        .iter()
        .find(|n| n.id == snapshot.working_copy)
        .expect("working copy node present");
    assert_eq!(wc_node.kind, NodeKind::WorkingCopy);
    assert_eq!(wc_node.description, "");
    assert!(wc_node.is_empty);
    assert!(!wc_node.has_conflict);
    assert_eq!(wc_node.author, "Test User");

    // Trunk appears as an immutable base carrying the main bookmark, and
    // the trunk bookmark points at it.
    let trunk_bookmark = snapshot
        .bookmarks
        .iter()
        .find(|b| b.is_trunk)
        .expect("trunk bookmark present");
    assert_eq!(trunk_bookmark.name, "main");
    assert_eq!(trunk_bookmark.sync, SyncState::LocalOnly);
    let trunk_node = snapshot
        .nodes
        .iter()
        .find(|n| n.id == trunk_bookmark.target)
        .expect("trunk node present");
    assert_eq!(trunk_node.kind, NodeKind::Immutable);
    assert!(trunk_node.bookmarks.contains(&"main".to_owned()));

    // The root commit is in the snapshot (the side stack sits on it), so
    // trunk links to it as a drawn parent and needs no elided link.
    let root_node = snapshot
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Immutable && n.id != trunk_node.id)
        .expect("root base present");
    assert_eq!(trunk_node.parents, vec![root_node.id.clone()]);
    assert!(trunk_node.elided_parents.is_empty());

    // The active workstream is the bookmark stack under the working copy.
    let active = snapshot
        .workstreams
        .iter()
        .find(|ws| ws.is_active)
        .expect("active workstream present");
    assert_eq!(active.node_ids.len(), 2);
    assert_eq!(active.node_ids[0], snapshot.working_copy);
    assert_eq!(active.bookmark.as_deref(), Some("feature-a"));
    assert_eq!(active.title, "Feature a");
    assert_eq!(active.behind_trunk, 0);
    assert_eq!(snapshot.workstreams[0].id, active.id);

    // Parent links stay within the snapshot's change-id namespace.
    let feature_id = &active.node_ids[1];
    assert_eq!(&wc_node.parents, std::slice::from_ref(feature_id));

    // The anonymous side commit forms its own workstream, one behind trunk.
    let side = snapshot
        .workstreams
        .iter()
        .find(|ws| !ws.is_active)
        .expect("sibling workstream present");
    assert_eq!(side.title, "wip: side experiment");
    assert_eq!(side.node_ids.len(), 1);
    assert!(side.bookmark.is_none());
    assert_eq!(side.behind_trunk, 1);

    // Local bookmarks without remotes are local-only.
    let feature_bookmark = snapshot
        .bookmarks
        .iter()
        .find(|b| b.name == "feature-a")
        .expect("feature bookmark present");
    assert_eq!(feature_bookmark.sync, SyncState::LocalOnly);
    assert!(feature_bookmark.remote.is_none());
    assert_eq!(&feature_bookmark.target, feature_id);

    // Operation log is newest-first with the head op marked current.
    assert!(snapshot.operations.len() >= 2);
    assert_eq!(snapshot.operations[0].description, "set up test stack");
    assert!(snapshot.operations[0].is_current);
    assert!(snapshot.operations.iter().skip(1).all(|op| !op.is_current));

    // The default workspace is reported with its working-copy node.
    assert_eq!(snapshot.workspaces.len(), 1);
    assert!(snapshot.workspaces[0].is_default);
    assert_eq!(
        snapshot.workspaces[0].working_copy_node.as_deref(),
        Some(snapshot.working_copy.as_str())
    );

    assert!(snapshot.conflicts.is_empty());
}

#[test]
fn snapshot_surfaces_tags_on_their_commits() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let mut tx = repo.start_transaction();

    let tagged = write_commit(&mut tx, vec![root_commit_id], "release: cut 1.0");
    tx.repo_mut()
        .set_local_tag_target(RefName::new("v1.0"), RefTarget::normal(tagged.id().clone()));
    tx.repo_mut()
        .set_local_tag_target(RefName::new("v1.0-rc1"), RefTarget::normal(tagged.id().clone()));

    let wc = write_commit(&mut tx, vec![tagged.id().clone()], "");
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up tagged history")).unwrap();

    let snapshot = test_backend().open(dir.path()).unwrap();

    // Both tags land on the tagged commit, in name order.
    let tagged_node = node_by_description(&snapshot, "release: cut 1.0");
    assert_eq!(tagged_node.tags, vec!["v1.0".to_owned(), "v1.0-rc1".to_owned()]);

    // Untagged commits carry none.
    let wc_node = snapshot
        .nodes
        .iter()
        .find(|n| n.id == snapshot.working_copy)
        .expect("working copy node present");
    assert!(wc_node.tags.is_empty());
}

/// ```text
/// root ── first ── wip (working copy) ──┐
///    │        └── other ────────────── joined
///    │        └─────────┐
///    └── side ──────── merged (main)
/// ```
/// The snapshot draws the parents of the work it draws and not the
/// parents of the bases under it: trunk's merge is drawn with one of
/// its two parents, and `parent_count` still says it is a merge.
#[test]
fn parent_count_counts_the_parents_the_snapshot_does_not_draw() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let mut tx = repo.start_transaction();
    let first = write_commit(&mut tx, vec![root_commit_id.clone()], "first");
    let side = write_commit(&mut tx, vec![root_commit_id], "side");
    let merged = write_commit(
        &mut tx,
        vec![first.id().clone(), side.id().clone()],
        "merge side",
    );
    let trunk = RefTarget::normal(merged.id().clone());
    tx.repo_mut().set_local_bookmark_target(RefName::new("main"), trunk);
    let wip = write_commit(&mut tx, vec![first.id().clone()], "wip");
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wip)).unwrap();
    let other = write_commit(&mut tx, vec![first.id().clone()], "other");
    write_commit(&mut tx, vec![wip.id().clone(), other.id().clone()], "joined");
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up merges")).unwrap();

    let snapshot = test_backend().open(dir.path()).unwrap();
    let first = node_by_description(&snapshot, "first");
    let wip = node_by_description(&snapshot, "wip");
    let other = node_by_description(&snapshot, "other");

    // Trunk's merge: the second parent is not in the snapshot at all.
    let merged = node_by_description(&snapshot, "merge side");
    assert!(!snapshot.nodes.iter().any(|n| n.description == "side"));
    assert_eq!(merged.parents, vec![first.id.clone()]);
    assert_eq!(merged.parent_count, 2);

    // A merge in the work that is drawn has both, and the counts agree.
    let joined = node_by_description(&snapshot, "joined");
    assert_eq!(joined.parents, vec![wip.id.clone(), other.id.clone()]);
    assert_eq!(joined.parent_count, 2);

    // An ordinary change has one parent, drawn (`wip` on `first`) or
    // not (`first` on the root).
    assert_eq!(wip.parents, vec![first.id.clone()]);
    assert_eq!(wip.parent_count, 1);
    assert!(first.parents.is_empty());
    assert_eq!(first.parent_count, 1);
}

/// jj abandons the working copy it leaves when that is empty and
/// undescribed, a head, and nothing else refers to it. The snapshot
/// says so by naming the parent such a working copy stands for, and
/// says nothing as soon as one of those stops being true.
#[test]
fn a_disposable_working_copy_stands_for_its_parent() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let root = dir.path();
    let backend = test_backend();
    let stands_for = |view: &SnapshotView| {
        backend.open_with(root, view).unwrap().working_copy_stands_for
    };
    let default = SnapshotView::default();

    // root ── trunk(main) ── feature(feature-a) ── wc (empty, undescribed)
    let before = backend.open(root).unwrap();
    let wc = before.working_copy.clone();
    let feature = node_by_description(&before, "feat: first change").id.clone();
    let side = node_by_description(&before, "wip: side experiment").id.clone();
    assert_eq!(stands_for(&default), Some(feature.clone()));

    // A local bookmark on it: jj keeps a commit a bookmark names.
    backend.create_bookmark(root, "wip", &wc).unwrap();
    assert_eq!(stands_for(&default), None);
    backend.delete_bookmark(root, "wip").unwrap();
    assert_eq!(stands_for(&default), Some(feature.clone()));

    // A local tag on it.
    let tag = |target: RefTarget| {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_tag_target(RefName::new("v0"), target);
        pollster::block_on(tx.commit("tag the working copy")).unwrap();
    };
    let wc_commit = {
        let (_workspace, repo) = backend.load_repo_at_head(root).unwrap();
        resolve_change_commit(&repo, &wc).unwrap()
    };
    tag(RefTarget::normal(wc_commit.id().clone()));
    assert_eq!(stands_for(&default), None);
    tag(RefTarget::absent());
    assert_eq!(stands_for(&default), Some(feature.clone()));

    // Another workspace whose working copy is the same commit.
    let second_workspace = |present: bool| {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let name = WorkspaceName::new("second");
        let mut tx = repo.start_transaction();
        if present {
            tx.repo_mut()
                .set_wc_commit(name.to_owned(), wc_commit.id().clone())
                .unwrap();
        } else {
            pollster::block_on(tx.repo_mut().remove_workspace(name)).unwrap();
        }
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("a second workspace")).unwrap();
    };
    second_workspace(true);
    assert_eq!(stands_for(&default), None);
    second_workspace(false);
    assert_eq!(stands_for(&default), Some(feature.clone()));

    // A child, which a view may well not draw. The Trunk lens shows
    // trunk's history and pins the working copy: nothing in what it
    // draws rests on the working copy, and jj would still keep it.
    let child = {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let below = resolve_change_commit(&repo, &wc).unwrap();
        let mut tx = repo.start_transaction();
        let child = write_commit(&mut tx, vec![below.id().clone()], "child of @");
        pollster::block_on(tx.commit("build on the working copy")).unwrap();
        child.id().hex()
    };
    let trunk_view = backend.open_with(root, &SnapshotView::Trunk).unwrap();
    assert!(trunk_view.nodes.iter().any(|n| n.id == wc), "the working copy is pinned");
    assert!(
        !trunk_view.nodes.iter().any(|n| n.parents.contains(&wc)),
        "the view hides the child"
    );
    assert_eq!(trunk_view.working_copy_stands_for, None);
    assert_eq!(stands_for(&default), None);
    backend.abandon_change(root, &child[..12]).unwrap();
    assert_eq!(stands_for(&default), Some(feature.clone()));

    // A description makes it a change of its own.
    backend.describe(root, &wc, "wip: described").unwrap();
    assert_eq!(stands_for(&default), None);
    backend.describe(root, &wc, "").unwrap();
    assert_eq!(stands_for(&default), Some(feature.clone()));

    // An undescribed empty merge is disposable too, and stands for
    // neither of its parents.
    {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let one = resolve_change_commit(&repo, &feature).unwrap();
        let two = resolve_change_commit(&repo, &side).unwrap();
        let mut tx = repo.start_transaction();
        let merge = write_commit(&mut tx, vec![one.id().clone(), two.id().clone()], "");
        pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &merge))
            .unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("an empty merge as the working copy")).unwrap();
    }
    let merged = backend.open(root).unwrap();
    let wc_node = merged.nodes.iter().find(|n| n.id == merged.working_copy).unwrap();
    assert!(wc_node.is_empty && wc_node.description.is_empty());
    assert_eq!(wc_node.parent_count, 2);
    assert_eq!(merged.working_copy_stands_for, None);
}

/// A working copy with edits is work, and one on the root has no
/// change under it to stand for.
#[test]
fn a_working_copy_with_edits_or_on_the_root_stands_for_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, _repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root = dir.path();
    let backend = test_backend();

    // A new repository: the working copy is empty and undescribed, on
    // the root commit.
    let fresh = backend.open(root).unwrap();
    let wc_node = fresh.nodes.iter().find(|n| n.id == fresh.working_copy).unwrap();
    assert!(wc_node.is_empty && wc_node.description.is_empty());
    assert_eq!(wc_node.parent_count, 1);
    assert_eq!(fresh.working_copy_stands_for, None);
    // No bookmark names a trunk here, so there is no trunk target.
    assert_eq!(fresh.trunk_bookmark, "");
    assert_eq!(fresh.trunk_target, None);

    // One described change up, an empty working copy stands for it.
    std::fs::write(root.join("notes.txt"), "one\n").unwrap();
    let base = backend.refresh(root).unwrap().working_copy;
    backend.describe(root, &base, "base").unwrap();
    backend.new_change(root, &base).unwrap();
    assert_eq!(backend.open(root).unwrap().working_copy_stands_for, Some(base));

    // A file saved into it, and the next refresh, end that.
    std::fs::write(root.join("notes.txt"), "two\n").unwrap();
    let edited = backend.refresh(root).unwrap();
    let wc_node = edited.nodes.iter().find(|n| n.id == edited.working_copy).unwrap();
    assert!(!wc_node.is_empty);
    assert_eq!(edited.working_copy_stands_for, None);
}

#[test]
fn view_lenses_draw_beyond_the_default_set() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();

    // The default view is what plain `open` serves, echoing its lens.
    let default = backend.open(dir.path()).unwrap();
    assert_eq!(default.view, SnapshotView::Workstreams);
    assert!(!default.truncated);

    // `All` covers everything the default drew (this fixture's history
    // is shallow enough to be all-mutable anyway).
    let all = backend.open_with(dir.path(), &SnapshotView::All).unwrap();
    assert_eq!(all.view, SnapshotView::All);
    assert!(!all.truncated);
    for node in &default.nodes {
        assert!(
            all.nodes.iter().any(|n| n.id == node.id),
            "all() lost node {}",
            node.id
        );
    }

    // `Trunk` replaces the default set: trunk history plus the pinned
    // working copy. The side stack disappears; the feature change stops
    // being a row but grounds the working copy as its base — and keeps
    // reading as mutable, since the lens changes nothing about what jj
    // would let you rewrite.
    let trunk = backend.open_with(dir.path(), &SnapshotView::Trunk).unwrap();
    assert_eq!(trunk.view, SnapshotView::Trunk);
    assert!(
        !trunk.nodes.iter().any(|n| n.description == "wip: side experiment"),
        "side stack is not trunk history"
    );
    let wc_node = trunk
        .nodes
        .iter()
        .find(|n| n.id == trunk.working_copy)
        .expect("working copy stays pinned");
    assert_eq!(wc_node.kind, NodeKind::WorkingCopy);
    let feature = trunk
        .nodes
        .iter()
        .find(|n| n.description == "feat: first change")
        .expect("feature grounds the pinned working copy");
    assert_eq!(feature.kind, NodeKind::Mutable);
    assert!(
        trunk.nodes.iter().any(|n| n.description == "release: cut 1.0"),
        "trunk history drawn"
    );

    // Workstream summaries survive lens views (the sidebar still knows
    // the stacks), even when their rows are not drawn.
    assert_eq!(trunk.workstreams.len(), default.workstreams.len());
}

#[test]
fn a_working_copy_on_the_second_parent_of_a_merge_has_a_focus_workstream() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let wc = repo
        .view()
        .get_wc_commit_id(workspace.workspace_name())
        .unwrap();
    let mut tx = repo.start_transaction();
    let first = write_commit(
        &mut tx,
        vec![repo.store().root_commit_id().clone()],
        "first",
    );
    write_commit(&mut tx, vec![first.id().clone(), wc.clone()], "merge");
    pollster::block_on(tx.commit("merge the working copy into another branch")).unwrap();

    let snapshot = test_backend().open(dir.path()).unwrap();
    let active = snapshot
        .workstreams
        .iter()
        .find(|stream| stream.is_active)
        .expect("the working copy has a workstream");
    assert_eq!(active.node_ids.as_slice(), std::slice::from_ref(&snapshot.working_copy));
    let mut grouped: Vec<_> = snapshot
        .workstreams
        .iter()
        .flat_map(|s| &s.node_ids)
        .collect();
    grouped.sort();
    let mut mutable: Vec<_> = snapshot
        .nodes
        .iter()
        .filter(|n| n.kind != NodeKind::Immutable)
        .map(|n| &n.id)
        .collect();
    mutable.sort();
    assert_eq!(grouped, mutable, "each side of the merge belongs to one workstream");
}

#[test]
fn capped_history_keeps_the_working_copy_and_visible_mutability() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let wc = repo
        .view()
        .get_wc_commit_id(workspace.workspace_name())
        .unwrap()
        .clone();
    let mut parent = wc.clone();
    let mut tx = repo.start_transaction();
    // Exactly one All History page, including root and the original
    // working copy. Leave the working copy at the bottom of the stack.
    for n in 2..MAX_VIEW_NODES {
        parent = write_commit(&mut tx, vec![parent], &format!("change {n}"))
            .id()
            .clone();
    }
    let repo = pollster::block_on(tx.commit("grow history above the working copy")).unwrap();
    let backend = test_backend();
    let working = display_id_of(repo.as_ref(), &wc).unwrap();
    let capped = backend.open(dir.path()).unwrap();
    assert!(capped.truncated);
    assert_eq!(capped.working_copy, working);
    assert!(capped
        .nodes
        .iter()
        .any(|node| node.id == working && node.kind == NodeKind::WorkingCopy));
    assert!(capped
        .workstreams
        .iter()
        .any(|stream| stream.is_active && stream.node_ids.contains(&working)));

    let all = backend.open_with(dir.path(), &SnapshotView::All).unwrap();
    assert_eq!(all.nodes.len(), MAX_VIEW_NODES);
    assert!(!all.truncated, "the last commit exactly fits");
    assert!(all
        .nodes
        .iter()
        .filter(|n| n.description.starts_with("change "))
        .all(|n| n.kind == NodeKind::Mutable));

    // A new copy of an old local change crosses the view limit. Its
    // other copy is outside the workstream window, but still ours.
    let original = node_by_description(&all, "change 2");
    let original = resolve_change_commit(&repo, &original.id).unwrap();
    let mut tx = repo.start_transaction();
    let copy = tx
        .repo_mut()
        .new_commit(vec![parent], original.tree())
        .set_change_id(original.change_id().clone())
        .set_description("one more");
    pollster::block_on(copy.write()).unwrap();
    pollster::block_on(tx.commit("exceed the view limit")).unwrap();
    let over = backend.open_with(dir.path(), &SnapshotView::All).unwrap();
    assert!(over.truncated);
    assert!(node_by_description(&over, "one more").diverged_here());
    let expanded = backend
        .graph_snapshot(dir.path(), Some(&SnapshotView::All), 1000, false)
        .unwrap();
    assert!(!expanded.truncated);
    assert_eq!(expanded.nodes.len(), MAX_VIEW_NODES + 1);
    assert!(node_by_description(&expanded, "one more").diverged_here());
    let work = backend
        .graph_snapshot(dir.path(), Some(&SnapshotView::Workstreams), 1000, false)
        .unwrap();
    assert!(!work.truncated);
    assert_eq!(work.working_copy, working);
}

#[test]
fn configured_log_applies_to_an_unspecified_graph_only() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    assert_eq!(
        backend.graph_snapshot(root, None, 0, false).unwrap().view,
        SnapshotView::Workstreams
    );
    write_repo_config(
        root,
        "revsets.log = 'my_log()'\n[revset-aliases]\n'my_log()' = 'all()'",
    );
    let graph = backend.graph_snapshot(root, None, 0, true).unwrap();
    assert_eq!(graph.view, SnapshotView::Configured);
    assert_eq!(
        graph.nodes,
        backend.open_with(root, &SnapshotView::All).unwrap().nodes
    );
    assert_eq!(backend.open(root).unwrap().view, SnapshotView::Workstreams);
    write_repo_config(root, "revsets.log = 'gone()'");
    assert_eq!(
        backend.graph_snapshot(root, None, 0, false).unwrap().view,
        SnapshotView::Workstreams
    );
    assert!(matches!(
        backend.open_with(root, &SnapshotView::Configured),
        Err(BackendError::RevsetInvalid(_))
    ));
}

#[test]
fn fileset_aliases_apply_to_tracking_and_revsets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    write_repo_config(root, "snapshot.auto-track = 'code()'\n[fileset-aliases]\n'code()' = 'glob:\"*.rs\"'");
    std::fs::write(root.join("keep.rs"), "tracked").unwrap();
    std::fs::write(root.join("skip.log"), "local").unwrap();
    backend.refresh(root).unwrap();
    let (workspace, repo) = backend.load_repo_at_head(root).unwrap();
    let matches = |files| {
        let text = format!("@ & files({files})");
        let expr = resolve_revset_text(&workspace, repo.as_ref(), &text).unwrap();
        !collect_revset(expr, repo.as_ref(), 1).unwrap().is_empty()
    };
    assert!(matches("code()"));
    assert!(!matches("\"skip.log\""));
}

#[test]
fn completed_refs_and_aliases_parse_with_the_repository_context() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    build_test_repo(root);
    let backend = test_backend();
    let (_, repo) = backend.load_repo_at_head(root).unwrap();
    let target = repo.view().get_local_bookmark(RefName::new("main")).clone();
    let mut tx = repo.start_transaction();
    tx.repo_mut()
        .set_local_tag_target(RefName::new("v1.0-beta"), target.clone());
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("literal@sign"), target);
    pollster::block_on(tx.commit("add references")).unwrap();
    write_repo_config(
        root,
        "[revset-aliases]\n'ours()'='mine()'\n'branch(x)'='ancestors(x)'\nhere='@'",
    );
    let index = backend.revset_index(root).unwrap();
    for (prefix, expected) in [
        ("our", "ours()"),
        ("he", "heads()"),
        ("her", "here"),
        ("def", "default@"),
        ("feature", "feature-a"),
        ("lit", r#""literal@sign""#),
        ("v1", "tags(exact:v1.0-beta)"),
        ("bran", "branch()"),
    ] {
        let choice = index
            .complete(prefix, prefix.len(), 5)
            .into_iter()
            .find(|c| c.text == expected)
            .unwrap_or_else(|| panic!("missing {expected}"));
        let mut revset = choice.text;
        if revset[choice.caret..].starts_with(')') {
            revset.insert(choice.caret, '@');
        }
        backend
            .open_with(
                root,
                &SnapshotView::Custom {
                    revset: revset.clone(),
                },
            )
            .unwrap_or_else(|e| panic!("{revset} - {e}"));
    }
}

#[test]
fn custom_view_answers_revsets_and_refuses_garbage() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();

    let lens = SnapshotView::Custom {
        revset: "bookmarks(exact:\"feature-a\")".into(),
    };
    let custom = backend.open_with(dir.path(), &lens).unwrap();
    assert_eq!(custom.view, lens);
    let feature = custom
        .nodes
        .iter()
        .find(|n| n.description == "feat: first change")
        .expect("revset target drawn");
    assert_eq!(feature.kind, NodeKind::Mutable);
    assert!(
        custom.nodes.iter().any(|n| n.id == custom.working_copy),
        "working copy stays pinned"
    );
    assert!(
        !custom.nodes.iter().any(|n| n.description == "wip: side experiment"),
        "commits outside the revset stay out"
    );

    // Unparseable text refuses with the dedicated error so the UI can
    // render it inline; so does a symbol that fails to resolve.
    let err = backend
        .open_with(
            dir.path(),
            &SnapshotView::Custom { revset: "oops((".into() },
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::RevsetInvalid(_)), "got {err:?}");
    let err = backend
        .open_with(
            dir.path(),
            &SnapshotView::Custom { revset: "no-such-bookmark".into() },
        )
        .unwrap_err();
    assert!(matches!(err, BackendError::RevsetInvalid(_)), "got {err:?}");
}

#[test]
fn bases_link_through_elided_history() {
    // trunk1 ── trunk2 ── trunk3(main) ── wc; old stack on trunk1.
    // trunk2 has no mutable child, so it stays out of the snapshot and
    // trunk3 must reach trunk1 through an elided link.
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let mut tx = repo.start_transaction();

    let trunk1 = write_commit(&mut tx, vec![root_commit_id], "trunk one");
    let trunk2 = write_commit(&mut tx, vec![trunk1.id().clone()], "trunk two");
    let trunk3 = write_commit(&mut tx, vec![trunk2.id().clone()], "trunk three");
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::normal(trunk3.id().clone()),
    );
    let wc = write_commit(&mut tx, vec![trunk3.id().clone()], "");
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
    write_commit(&mut tx, vec![trunk1.id().clone()], "wip: old stack");
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up elided history")).unwrap();

    let snapshot = test_backend().open(dir.path()).unwrap();

    let find = |desc: &str| {
        snapshot
            .nodes
            .iter()
            .find(|n| n.description == desc)
            .unwrap_or_else(|| panic!("{desc} present"))
    };
    let t3 = find("trunk three");
    let t1 = find("trunk one");
    assert_eq!(t3.kind, NodeKind::Immutable);
    assert_eq!(t1.kind, NodeKind::Immutable);
    // trunk2 is not drawn anywhere.
    assert!(!snapshot.nodes.iter().any(|n| n.description == "trunk two"));

    // trunk3's direct parent is outside the snapshot, so it carries an
    // elided link to trunk1 instead of a drawn parent.
    assert!(t3.parents.is_empty());
    assert_eq!(t3.elided_parents, vec![t1.id.clone()]);
    // trunk1's parent (the root) is not drawn and nothing visible sits
    // below it: a true terminal elision.
    assert!(t1.parents.is_empty());
    assert!(t1.elided_parents.is_empty());
}

#[test]
fn refresh_sees_new_operations() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let first = test_backend().open(dir.path()).unwrap();

    // Mutate the repo out-of-band, as the CLI would.
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        dir.path(),
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let mut tx = repo.start_transaction();
    let wc_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    write_commit(&mut tx, vec![wc_id], "feat: stacked on top");
    pollster::block_on(tx.commit("write stacked change")).unwrap();

    let second = test_backend().open(dir.path()).unwrap();
    assert_eq!(second.operations[0].description, "write stacked change");
    assert!(second.nodes.len() > first.nodes.len());
}

#[test]
fn operations_carry_user_and_effects() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();

    // Op 1: two commits, two bookmarks, working copy onto one of them.
    let mut tx = repo.start_transaction();
    let first = write_commit(&mut tx, vec![root_commit_id.clone()], "first change");
    let second = write_commit(&mut tx, vec![root_commit_id], "second change");
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(first.id().clone()));
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("temp"), RefTarget::normal(first.id().clone()));
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &first)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    let repo = pollster::block_on(tx.commit("set up bookmarks")).unwrap();

    // Op 2: move a bookmark to a different change, delete one, and move
    // the working copy to a different change.
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::normal(second.id().clone()),
    );
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("temp"), RefTarget::absent());
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &second)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    let repo = pollster::block_on(tx.commit("rearrange bookmarks")).unwrap();

    let backend = test_backend();
    assert!(backend.open(dir.path()).unwrap().operations[0].is_current);

    // Op 3: rewrite the bookmarked commit in place (same change id, like
    // a describe). The bookmark and working copy follow the rewrite, but
    // at change granularity nothing moved.
    let mut tx = repo.start_transaction();
    let rewritten = tx
        .repo_mut()
        .rewrite_commit(&second)
        .block_on()
        .set_description("second change, described")
        .write();
    let rewritten = pollster::block_on(rewritten).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    let repo = pollster::block_on(tx.commit("describe the change")).unwrap();

    // Modify/delete has one present target, even on both sides of the operation.
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::from_legacy_form([first.id().clone()], [rewritten.id().clone()]),
    );
    let repo = tx.commit("modify or delete").block_on().unwrap();
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("main"),
        RefTarget::normal(rewritten.id().clone()),
    );
    tx.commit("keep the change").block_on().unwrap();

    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations,
        test_backend().open(dir.path()).unwrap().operations
    );
    let find = |desc: &str| {
        snapshot
            .operations
            .iter()
            .find(|op| op.description == desc)
            .unwrap_or_else(|| panic!("operation '{desc}' present"))
    };

    let setup = find("set up bookmarks");
    assert_eq!(setup.user, "test-user@test-host");
    assert!(!setup.is_snapshot);
    let setup_labels: Vec<&str> =
        setup.effects.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(setup_labels, ["main created", "temp created", "working copy moved"]);
    assert_eq!(setup.effects[0].kind, OpEffectKind::Bookmark);
    assert_eq!(setup.effects[2].kind, OpEffectKind::WorkingCopy);
    assert_eq!(setup.more_effects, 0);

    let rearrange = find("rearrange bookmarks");
    let rearrange_labels: Vec<&str> =
        rearrange.effects.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(rearrange_labels, ["main moved", "temp deleted", "working copy moved"]);

    // The in-place rewrite reports no effects: the bookmark and working
    // copy still point at the same change.
    let describe = find("describe the change");
    assert!(describe.effects.is_empty(), "got {:?}", describe.effects);
    assert_eq!(find("modify or delete").effects[0].label, "main conflicted");
    assert_eq!(find("keep the change").effects[0].label, "main resolved");
}

#[test]
fn change_detail_classifies_files_against_parent() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // base: adds two files; child: modifies one, adds one, removes one.
    let base_tree = file_tree(&store, &[("README.md", "hello\n"), ("src/main.rs", "fn main() {}\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
    let child_tree = file_tree(&store, &[("src/lib.rs", "pub fn lib() {}\n"), ("src/main.rs", "fn main() { lib(); }\n")]);
    let child = write_commit_with_tree(&mut tx, vec![base.id().clone()], "child", child_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up file history")).unwrap();

    let snapshot = test_backend().open(dir.path()).unwrap();
    let child_id = snapshot.working_copy.clone();
    let base_id = snapshot
        .nodes
        .iter()
        .find(|n| n.description == "base")
        .unwrap()
        .id
        .clone();

    let detail = test_backend().change_detail(dir.path(), &child_id).unwrap();
    assert_eq!(detail.id, child_id);
    assert!(!detail.truncated);
    let by_path: Vec<(&str, FileStatus)> = detail
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.status))
        .collect();
    assert_eq!(
        by_path,
        vec![
            ("README.md", FileStatus::Removed),
            ("src/lib.rs", FileStatus::Added),
            ("src/main.rs", FileStatus::Modified),
        ]
    );
    assert!(detail.files.iter().all(|f| !f.has_conflict));

    // The base commit sits on the empty root tree: everything is an add.
    let base_detail = test_backend().change_detail(dir.path(), &base_id).unwrap();
    assert!(base_detail
        .files
        .iter()
        .all(|f| f.status == FileStatus::Added));
    assert_eq!(base_detail.files.len(), 2);

    // Unknown change ids surface as ChangeMissing, not a generic
    // failure — both unparseable ids and valid prefixes with no match.
    let err = test_backend().change_detail(dir.path(), "not-a-change-id").unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)));
    let err = test_backend()
        .change_detail(dir.path(), "kkkkkkkkkkkkkkkk")
        .unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)));
}

#[test]
fn a_diff_reads_the_operation_that_supplied_its_change_ids() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    build_test_repo(root);
    let backend = test_backend();
    let path = root.join("notes.txt");
    std::fs::write(&path, "first version\n").unwrap();
    let shown = backend.refresh(root).unwrap();
    let change = &shown.working_copy;
    let base = &shown.bookmarks.iter().find(|b| b.is_trunk).unwrap().target;
    let op = &shown.operations[0].id;
    let own_diff = backend.change_diff(root, change).unwrap();
    let comparison = backend.compare_diff(root, base, change).unwrap();

    std::fs::write(&path, "another version\n").unwrap();
    let newer = backend.refresh(root).unwrap();
    assert_eq!(&newer.working_copy, change);
    assert_ne!(backend.change_diff(root, change).unwrap(), own_diff);
    assert_eq!(
        backend
            .diff_at_operation(root, op, None, change, false)
            .unwrap(),
        own_diff
    );
    assert_eq!(
        backend
            .diff_at_operation(root, op, Some(base), change, false)
            .unwrap(),
        comparison
    );
    assert_eq!(
        backend.open(root).unwrap().operations[0].id,
        newer.operations[0].id
    );
}

#[test]
fn ignored_whitespace_only_changes_the_requested_diff() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    build_test_repo(root);
    let backend = test_backend();
    let path = root.join("spacing.rs");
    std::fs::write(&path, "let a = 1;\nlet b = 2;\n").unwrap();
    let base = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &base).unwrap();
    std::fs::write(&path, "    let a=1;\nlet b = 3;\n").unwrap();
    let shown = backend.refresh(root).unwrap();
    let id = &shown.working_copy;
    let op = &shown.operations[0].id;
    for from in [None, Some(base.as_str())] {
        let added = |ignore| {
            let diff = backend
                .diff_at_operation(root, op, from, id, ignore)
                .unwrap();
            line_texts(&text_hunks(&diff, "spacing.rs")[0], DiffLineKind::Added)
        };
        assert_eq!(added(true), ["let b = 3;"]);
        assert_eq!(added(false), ["    let a=1;", "let b = 3;"]);
    }
}

#[test]
fn hunk_labels_carry_forward_until_the_next_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    build_test_repo(root);
    let backend = test_backend();
    let path = root.join("table.rs");
    let mut lines: Vec<_> = (0..48).map(|i| format!("    record({i});\n")).collect();
    lines[0] = "fn first() {\n".into();
    lines[22] = "}\n".into();
    // The third hunk starts on this declaration. It labels the fourth hunk.
    lines[23] = "fn second() {\n".into();
    lines[47] = "}\n".into();
    std::fs::write(&path, lines.concat()).unwrap();
    let parent = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &parent).unwrap();
    for i in [1, 13, 26, 40] {
        lines[i] = format!("    update({i});\n");
    }
    std::fs::write(path, lines.concat()).unwrap();
    let child = backend.refresh(root).unwrap().working_copy;
    let diff = backend.change_diff(root, &child).unwrap();
    let labels: Vec<_> = text_hunks(&diff, "table.rs")
        .iter()
        .map(|h| h.context.as_deref())
        .collect();
    assert_eq!(
        labels,
        [None, Some("fn first() {"), Some("fn first() {"), Some("fn second() {")]
    );
}

#[test]
fn change_diff_builds_unified_hunks() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_main = "fn main() {\n    let total = sum(1, 2);\n    println!(\"{total}\");\n}\n\nfn sum(a: i32, b: i32) -> i32 {\n    a + b\n}\n";
    let child_main = "fn main() {\n    let total = sum(3, 4);\n    println!(\"{total}\");\n}\n\nfn sum(a: i32, b: i32) -> i32 {\n    a + b\n}\n";

    let base_tree = file_tree(
        &store,
        &[("README.md", "hello\nworld\n"), ("src/main.rs", base_main)],
    );
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
    let child_tree = file_tree(
        &store,
        &[
            ("empty.txt", b"" as &[u8]),
            ("firmware.bin", b"\x00\x01\x02\x03"),
            ("logo.png", b"\x89PNG\x00\x01binary"),
            ("src/main.rs", child_main.as_bytes()),
        ],
    );
    let child = write_commit_with_tree(&mut tx, vec![base.id().clone()], "child", child_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up diff history")).unwrap();

    let snapshot = test_backend().open(dir.path()).unwrap();
    let child_id = snapshot.working_copy.clone();

    let diff = test_backend().change_diff(dir.path(), &child_id).unwrap();
    assert_eq!(diff.id, child_id);
    assert!(!diff.truncated);
    let by_path: Vec<(&str, FileStatus)> = diff
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.status))
        .collect();
    assert_eq!(
        by_path,
        vec![
            ("README.md", FileStatus::Removed),
            ("empty.txt", FileStatus::Added),
            ("firmware.bin", FileStatus::Added),
            ("logo.png", FileStatus::Added),
            ("src/main.rs", FileStatus::Modified),
        ]
    );
    let by_path: std::collections::HashMap<&str, &FileDiff> =
        diff.files.iter().map(|f| (f.path.as_str(), f)).collect();

    // A removed text file is one hunk of removed lines from line 1.
    let readme = by_path["README.md"];
    let FileDiffContent::Text {
        hunks, truncated, ..
    } = &readme.content
    else {
        panic!("README.md should diff as text");
    };
    assert!(!truncated);
    assert_eq!(hunks.len(), 1);
    assert_eq!((hunks[0].old_start, hunks[0].new_start), (1, 1));
    assert!(hunks[0]
        .lines
        .iter()
        .all(|l| l.kind == DiffLineKind::Removed));
    let texts: Vec<String> = hunks[0]
        .lines
        .iter()
        .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
        .collect();
    assert_eq!(texts, vec!["hello", "world"]);

    // An empty added file has no hunks but still diffs as text.
    assert_eq!(
        by_path["empty.txt"].content,
        FileDiffContent::Text {
            gaps: vec![],
            hunks: vec![],
            truncated: false
        }
    );

    // Binary bytes at an image path compare as pictures: the absent
    // old side stays None, the new side inlines its bytes as base64.
    assert_eq!(
        by_path["logo.png"].content,
        FileDiffContent::Image {
            old: None,
            new: Some(ImageContent {
                mime: "image/png".to_owned(),
                size: 12,
                data: Some(
                    base64::engine::general_purpose::STANDARD
                        .encode(b"\x89PNG\x00\x01binary")
                ),
            }),
        }
    );

    // Null bytes at a non-image path stay binary, reported by size.
    assert_eq!(
        by_path["firmware.bin"].content,
        FileDiffContent::Binary {
            old_size: None,
            new_size: Some(4),
        }
    );

    // The modified file gets context lines around the change and
    // word-level intraline segments on the changed pair.
    let main_rs = by_path["src/main.rs"];
    let FileDiffContent::Text { hunks, .. } = &main_rs.content else {
        panic!("src/main.rs should diff as text");
    };
    assert_eq!(hunks.len(), 1);
    assert_eq!((hunks[0].old_start, hunks[0].new_start), (1, 1));
    let kinds: Vec<DiffLineKind> = hunks[0].lines.iter().map(|l| l.kind).collect();
    assert_eq!(
        kinds,
        vec![
            DiffLineKind::Context,
            DiffLineKind::Removed,
            DiffLineKind::Added,
            DiffLineKind::Context,
            DiffLineKind::Context,
            DiffLineKind::Context,
        ]
    );
    let removed = &hunks[0].lines[1];
    assert!(removed.segments.iter().any(|s| s.changed));
    assert!(removed.segments.iter().any(|s| !s.changed));
    let removed_text: String = removed.segments.iter().map(|s| s.text.as_str()).collect();
    assert_eq!(removed_text, "    let total = sum(1, 2);");
    // The changed pair links to each other; context lines don't pair.
    assert_eq!(hunks[0].lines[1].pair, Some(2));
    assert_eq!(hunks[0].lines[2].pair, Some(1));
    assert!(hunks[0]
        .lines
        .iter()
        .enumerate()
        .all(|(k, l)| l.pair.is_some() == (k == 1 || k == 2)));
    // No segment carries the layout newline.
    assert!(diff.files.iter().all(|f| match &f.content {
        FileDiffContent::Text { hunks, .. } => hunks
            .iter()
            .flat_map(|h| &h.lines)
            .flat_map(|l| &l.segments)
            .all(|s| !s.text.contains('\n')),
        _ => true,
    }));

    let err = test_backend().change_diff(dir.path(), "not-a-change-id").unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)));
}

#[test]
fn evolution_excludes_edits_inherited_from_a_new_parent() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let base = build_colocated_repo(root, &backend);
    std::fs::write(root.join("notes"), "old\n").unwrap();
    let change = backend.refresh(root).unwrap().working_copy;
    backend.describe(root, &change, "notes").unwrap();
    let old = node_by_description(&backend.open(root).unwrap(), "notes")
        .commit_id
        .clone();
    backend.new_change(root, &base).unwrap();
    std::fs::write(root.join("file.txt"), "upstream\n").unwrap();
    let upstream = backend.refresh(root).unwrap().working_copy;
    backend.rebase_change(root, &change, &upstream).unwrap();
    backend.edit_change(root, &change).unwrap();
    assert!(backend
        .interdiff(root, &old, &change)
        .unwrap()
        .files
        .is_empty());
    assert_eq!(
        backend.compare_diff(root, &old, &change).unwrap().files[0].path,
        "file.txt"
    );

    std::fs::write(root.join("notes"), "new\n").unwrap();
    let after = backend.refresh(root).unwrap();
    let new = node_by_description(&after, "notes").commit_id.clone();
    let diff = backend.interdiff(root, &old, &new).unwrap();
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].path, "notes");
    let op = &after.operations[0].id;
    assert_eq!(
        backend
            .diff_at_operation(root, op, Some(&old), &new, false)
            .unwrap(),
        diff
    );

    // A restore must match that preview, including when another client
    // saved a new version between the preview and the confirmation.
    std::fs::write(root.join("notes"), "just saved\n").unwrap();
    assert!(backend.restore_change_version(root, &new, &old).is_err());
    assert_eq!(
        std::fs::read_to_string(root.join("notes")).unwrap(),
        "just saved\n"
    );
    let current = node_by_description(&backend.refresh(root).unwrap(), "notes")
        .commit_id
        .clone();
    let restored = backend
        .restore_change_version(root, &current, &old)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt")).unwrap(),
        "upstream\n"
    );
    assert_eq!(
        std::fs::read_to_string(root.join("notes")).unwrap(),
        "old\n"
    );
    assert!(backend
        .interdiff(root, &old, &restored.target_change.unwrap())
        .unwrap()
        .files
        .is_empty());
}

#[test]
fn compare_diff_spans_the_changes_between_two_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // base → mid → top: a file added mid-span then edited again, one
    // removed late, one untouched throughout.
    let base_tree = file_tree(&store, &[("keep.txt", "kept\n"), ("notes.md", "alpha\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
    let mid_tree = file_tree(
        &store,
        &[
            ("keep.txt", "kept\n"),
            ("notes.md", "alpha\nbeta\n"),
            ("new.rs", "fn new() {}\n"),
        ],
    );
    let mid = write_commit_with_tree(&mut tx, vec![base.id().clone()], "mid", mid_tree);
    let top_tree = file_tree(&store, &[("keep.txt", "kept\n"), ("new.rs", "fn newer() {}\n")]);
    let top = write_commit_with_tree(&mut tx, vec![mid.id().clone()], "top", top_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &top)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up compare history")).unwrap();

    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();
    let base_id = node_by_description(&snapshot, "base").id.clone();
    let top_id = node_by_description(&snapshot, "top").id.clone();

    // Forward: one diff covering everything between the two trees. The
    // file added mid-span arrives as an add with its final content; the
    // late removal is a removal; the untouched file does not appear.
    let diff = backend.compare_diff(dir.path(), &base_id, &top_id).unwrap();
    assert_eq!(diff.id, top_id);
    assert_eq!(diff.from.as_deref(), Some(base_id.as_str()));
    assert!(!diff.truncated);
    let by_path: Vec<(&str, FileStatus)> =
        diff.files.iter().map(|f| (f.path.as_str(), f.status)).collect();
    assert_eq!(
        by_path,
        vec![("new.rs", FileStatus::Added), ("notes.md", FileStatus::Removed)]
    );
    let FileDiffContent::Text { hunks, .. } = &diff.files[0].content else {
        panic!("new.rs should diff as text");
    };
    let added: String = hunks
        .iter()
        .flat_map(|h| &h.lines)
        .flat_map(|l| &l.segments)
        .map(|s| s.text.as_str())
        .collect();
    assert_eq!(added, "fn newer() {}", "final tree state, not one change's edit");

    // From a descendant the same diff simply reads in reverse.
    let reversed = backend.compare_diff(dir.path(), &top_id, &base_id).unwrap();
    let by_path: Vec<(&str, FileStatus)> = reversed
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.status))
        .collect();
    assert_eq!(
        by_path,
        vec![("new.rs", FileStatus::Removed), ("notes.md", FileStatus::Added)]
    );

    // A change against itself has nothing to show, and unknown ends
    // surface as the usual ChangeMissing.
    let same = backend.compare_diff(dir.path(), &top_id, &top_id).unwrap();
    assert!(same.files.is_empty());
    let err = backend
        .compare_diff(dir.path(), "kkkkkkkkkkkkkkkk", &top_id)
        .unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)));
}

fn node_by_description<'a>(snapshot: &'a RepoSnapshot, description: &str) -> &'a GraphNode {
    snapshot
        .nodes
        .iter()
        .find(|n| n.description == description)
        .unwrap_or_else(|| panic!("node \u{201c}{description}\u{201d} present"))
}

#[test]
fn search_history_reports_introductions_not_moves() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // intro adds the token once; shuffle only moves it within the file
    // (same count — the pickaxe must skip it); dup adds a second copy
    // and a file whose *name* carries the token.
    let intro_tree = file_tree(&store, &[("a.rs", "fn alpha() {}\nmagic_token\n")]);
    let intro =
        write_commit_with_tree(&mut tx, vec![root_commit_id], "add the token", intro_tree);
    let shuffle_tree = file_tree(&store, &[("a.rs", "magic_token\nfn alpha() {}\n")]);
    let shuffle =
        write_commit_with_tree(&mut tx, vec![intro.id().clone()], "shuffle lines", shuffle_tree);
    let dup_tree = file_tree(
        &store,
        &[
            ("a.rs", "magic_token\nfn alpha() {}\nmagic_token\n"),
            ("docs/magic_token_notes.md", "notes\n"),
        ],
    );
    let dup =
        write_commit_with_tree(&mut tx, vec![shuffle.id().clone()], "duplicate the token", dup_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &dup)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up search history")).unwrap();

    let backend = test_backend();
    // Matching folds ASCII case both ways.
    let result = backend.search_history(dir.path(), "MAGIC_token").unwrap();
    assert_eq!(result.query, "MAGIC_token");
    assert!(!result.truncated);
    assert!(result.scanned >= 3, "walked the whole history: {}", result.scanned);
    let descriptions: Vec<&str> =
        result.hits.iter().map(|h| h.description.as_str()).collect();
    assert_eq!(
        descriptions,
        vec!["duplicate the token", "add the token"],
        "newest first, pure moves skipped"
    );

    // Hits address changes exactly like snapshot nodes, so jumping works.
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(result.hits[1].id, node_by_description(&snapshot, "add the token").id);

    let dup_hit = &result.hits[0];
    let a = dup_hit.files.iter().find(|f| f.path == "a.rs").unwrap();
    assert_eq!((a.added, a.removed, a.path_match), (2, 1, false));
    let notes = dup_hit
        .files
        .iter()
        .find(|f| f.path == "docs/magic_token_notes.md")
        .unwrap();
    assert!(notes.path_match, "filename matches count as hits");
    let intro_hit = &result.hits[1];
    let a = intro_hit.files.iter().find(|f| f.path == "a.rs").unwrap();
    assert_eq!((a.added, a.removed), (1, 0));

    // A path-only query finds every change touching that file.
    let by_path = backend.search_history(dir.path(), "a.rs").unwrap();
    let descriptions: Vec<&str> =
        by_path.hits.iter().map(|h| h.description.as_str()).collect();
    assert_eq!(
        descriptions,
        vec!["duplicate the token", "shuffle lines", "add the token"]
    );

    // Empty and blank queries answer empty without walking.
    let empty = backend.search_history(dir.path(), "   ").unwrap();
    assert!(empty.hits.is_empty());
    assert_eq!(empty.scanned, 0);
}

#[test]
fn count_occurrences_folds_ascii_case_without_overlap() {
    use history::count_occurrences_ci;
    assert_eq!(count_occurrences_ci(b"aaaa", b"aa"), 2, "non-overlapping");
    assert_eq!(count_occurrences_ci(b"FooBar foobar FOOBAR", b"foobar"), 3);
    assert_eq!(count_occurrences_ci(b"", b"x"), 0);
    assert_eq!(count_occurrences_ci(b"x", b""), 0);
    // Non-ASCII bytes compare exactly; ASCII around them still folds.
    assert_eq!(count_occurrences_ci("Grüße GRüSSE".as_bytes(), "grüße".as_bytes()), 1);
}

/// The on-disk working-copy state must track the operation a mutation
/// created, or the next CLI command would report a stale workspace.
fn assert_workspace_fresh(root: &Path) {
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        root,
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    assert_eq!(workspace.working_copy().operation_id(), repo.op_id());
}

#[test]
fn describe_sets_description_and_keeps_workspace_fresh() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();

    let outcome = backend.describe(dir.path(), &wc_id, "wip: now described").unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, format!("Described {wc_id}"));

    let after = backend.open(dir.path()).unwrap();
    // The change id is stable across the rewrite and stays the working copy.
    assert_eq!(after.working_copy, wc_id);
    let wc_node = node_by_description(&after, "wip: now described");
    assert_eq!(wc_node.id, wc_id);
    assert_eq!(wc_node.kind, NodeKind::WorkingCopy);

    // The mutation is one operation, current, named like the CLI's, and
    // an in-place rewrite reports no bookmark/working-copy effects.
    let op = &after.operations[0];
    assert!(op.description.starts_with("describe commit "));
    assert!(op.is_current);
    assert!(op.effects.is_empty(), "got {:?}", op.effects);
    assert_eq!(
        op.id,
        outcome.operation_id.unwrap(),
        "breadcrumb names the recorded operation"
    );

    assert_workspace_fresh(dir.path());
}

#[test]
fn describe_mid_stack_rebases_descendants() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let wc_commit_before = node_by_description(&before, "").commit_id.clone();

    backend.describe(dir.path(), &feature_id, "feat: renamed").unwrap();

    let after = backend.open(dir.path()).unwrap();
    let feature = node_by_description(&after, "feat: renamed");
    assert_eq!(feature.id, feature_id);

    // The working copy rebased onto the rewritten parent: same change,
    // new commit, parent link intact.
    let wc_node = after
        .nodes
        .iter()
        .find(|n| n.id == after.working_copy)
        .expect("working copy present");
    assert_ne!(wc_node.commit_id, wc_commit_before);
    assert_eq!(wc_node.parents, vec![feature_id.clone()]);

    // The bookmark followed the rewrite (same change → no move effect).
    let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
    assert_eq!(bookmark.target, feature_id);
    assert!(after.operations[0].effects.is_empty());

    assert_workspace_fresh(dir.path());
}

#[test]
fn describe_refuses_immutable_and_unknown_changes() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();

    // Trunk is immutable under the default aliases.
    let trunk_id = node_by_description(&snapshot, "release: cut 1.0").id.clone();
    let err = backend.describe(dir.path(), &trunk_id, "rewrite trunk").unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)));

    // The root change id resolves but is always immutable.
    let err = backend.describe(dir.path(), "zzzzzzzz", "ghost").unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)));

    let err = backend
        .describe(dir.path(), "kkkkkkkkkkkkkkkk", "ghost")
        .unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)));

    // Nothing was recorded.
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations[0].description, "set up test stack");
}

#[test]
fn describe_with_same_description_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();
    let wc_id = snapshot.working_copy.clone();

    backend.describe(dir.path(), &wc_id, "wip: stable text").unwrap();
    let described = backend.open(dir.path()).unwrap();

    let outcome = backend.describe(dir.path(), &wc_id, "wip: stable text").unwrap();
    assert!(outcome.operation_id.is_none());
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations.len(), described.operations.len());
}

/// Materializes the current working-copy commit on disk so the
/// workspace state matches the repo head, like a CLI checkout would.
fn check_out_working_copy(root: &Path) {
    let settings = test_settings();
    let mut workspace = load_workspace(
        &settings,
        root,
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let wc_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    let commit = repo.store().get_commit(&wc_id).unwrap();
    pollster::block_on(workspace.check_out(repo.op_id().clone(), None, &commit)).unwrap();
}

#[test]
fn new_change_starts_empty_working_copy_even_on_immutable_parents() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let old_wc = before.working_copy.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();

    // Trunk is immutable; starting a new change on it is still allowed —
    // nothing is rewritten.
    let outcome = backend.new_change(dir.path(), &trunk_id).unwrap();
    assert!(outcome.operation_id.is_some());

    let after = backend.open(dir.path()).unwrap();
    let new_wc = after.working_copy.clone();
    assert_ne!(new_wc, old_wc);
    assert_eq!(outcome.target_change.as_deref(), Some(new_wc.as_str()));
    assert_eq!(outcome.summary, format!("Started {new_wc} on {trunk_id}"));

    let wc_node = after.nodes.iter().find(|n| n.id == new_wc).unwrap();
    assert_eq!(wc_node.kind, NodeKind::WorkingCopy);
    assert_eq!(wc_node.parents, vec![trunk_id]);
    assert!(wc_node.is_empty);
    assert!(wc_node.description.is_empty());

    // The old working copy was empty and undescribed — discardable, so
    // moving away abandoned it, like the CLI.
    assert!(!after.nodes.iter().any(|n| n.id == old_wc));

    assert_eq!(after.operations[0].description, "new empty commit");
    assert!(after.operations[0].is_current);
    assert_workspace_fresh(dir.path());
}

/// A feature branch that trunk has moved past, in a colocated
/// repository, with an empty working copy on the branch:
///
/// ```text
/// first ── shared ── feature work (feature) ── @
///               └── trunk moves on (main)
/// ```
///
/// `shared` holds `base`, and each side changes its own files on top.
/// Answers the ids of the feature change and of trunk's.
fn branch_behind_trunk(
    root: &Path,
    backend: &JjBackend,
    base: &[(&str, &str)],
    ours: &[(&str, &str)],
    theirs: &[(&str, &str)],
) -> (String, String) {
    let first = build_colocated_repo(root, backend);
    let (shared, _) = record_change(root, backend, &first, "shared", base);
    backend.move_bookmark(root, "main", &shared).unwrap();
    let (feature, _) = record_change(root, backend, &shared, "feature work", ours);
    backend.create_bookmark(root, "feature", &feature).unwrap();
    let (trunk, _) = record_change(root, backend, &shared, "trunk moves on", theirs);
    backend.move_bookmark(root, "main", &trunk).unwrap();
    backend.new_change(root, &feature).unwrap();
    (feature, trunk)
}

/// `branch_behind_trunk` whose two sides touch different files.
fn clean_branch_behind_trunk(root: &Path, backend: &JjBackend) -> (String, String) {
    branch_behind_trunk(
        root,
        backend,
        &[("base.txt", "base\n")],
        &[("feature.txt", "f\n")],
        &[("trunk.txt", "t\n")],
    )
}

const MERGE_MESSAGE: &str = "Merge branch 'main' into feature";

/// A request for a merge of `parents` and nothing else.
fn merge_of(parents: &[String]) -> NewMergeRequest<'_> {
    NewMergeRequest {
        parents,
        description: MERGE_MESSAGE,
        move_bookmarks: &[],
    }
}

fn node_with_id<'a>(snapshot: &'a RepoSnapshot, id: &str) -> &'a GraphNode {
    snapshot
        .nodes
        .iter()
        .find(|n| n.id == id)
        .unwrap_or_else(|| panic!("no node {id}"))
}

/// The case the action is for: a mutable branch tip and immutable
/// trunk. The merge has both as parents in the order given and the
/// description it was given, and it is finished: the working copy is a
/// new empty change on top of it. All of it is one operation, and
/// neither parent is rewritten.
#[test]
fn a_clean_merge_is_finished_and_a_new_working_copy_sits_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let before = backend.open(root).unwrap();
    let old_wc = before.working_copy.clone();
    assert_eq!(node_with_id(&before, &feature).kind, NodeKind::Mutable);
    assert_eq!(node_with_id(&before, &trunk).kind, NodeKind::Immutable);

    let parents = [feature.clone(), trunk.clone()];
    let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
    let merge = outcome.target_change.clone().expect("the outcome names the merge");
    assert_eq!(outcome.summary, format!("Started merge {merge} on {feature} and {trunk}"));

    let after = backend.open(root).unwrap();
    let node = node_with_id(&after, &merge);
    assert_eq!(node.parents, parents, "both parents, in the order given");
    assert_eq!(node.parent_count, 2);
    assert_eq!(node.description, MERGE_MESSAGE);
    assert_eq!(node.kind, NodeKind::Mutable);
    assert!(!node.has_conflict);
    assert!(node.is_empty, "what the parents bring is not a change of the merge's own");
    for parent in &parents {
        assert_eq!(
            node_with_id(&after, parent).commit_id,
            node_with_id(&before, parent).commit_id,
            "nothing is rewritten"
        );
    }

    // The working copy is a new empty change on the merge. The one it
    // left was empty and undescribed, so it is gone, as after `jj new`.
    let wc = node_with_id(&after, &after.working_copy);
    assert_ne!(wc.id, merge);
    assert_eq!(wc.kind, NodeKind::WorkingCopy);
    assert_eq!(wc.parents, vec![merge.clone()]);
    assert!(wc.is_empty && wc.description.is_empty());
    assert_eq!(after.working_copy_stands_for.as_deref(), Some(merge.as_str()));
    assert!(!after.nodes.iter().any(|n| n.id == old_wc));
    // Both sides' files are on disk.
    for file in ["base.txt", "feature.txt", "trunk.txt"] {
        assert!(root.join(file).exists(), "{file} is checked out");
    }

    // The merge sits on the branch's chain, in the working copy's
    // workstream.
    let active = after.workstreams.iter().find(|w| w.is_active).unwrap();
    assert_eq!(active.node_ids, [wc.id.clone(), merge.clone(), feature.clone()]);
    assert_eq!(active.bookmark.as_deref(), Some("feature"));

    // One operation.
    assert_eq!(after.operations[0].description, "new merge commit");
    assert_eq!(Some(&after.operations[0].id), outcome.operation_id.as_ref());
    assert_eq!(after.operations[1].id, before.operations[0].id);
    assert_workspace_fresh(root);
}

/// Both sides changed the same line: the merge is made all the same,
/// holds the conflict, and is itself the working copy, where it can be
/// resolved.
#[test]
fn a_merge_of_overlapping_edits_holds_the_conflict_and_is_the_working_copy() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = branch_behind_trunk(
        root,
        &backend,
        &[("notes.txt", "one\n")],
        &[("notes.txt", "ours\n")],
        &[("notes.txt", "theirs\n")],
    );
    let before = backend.open(root).unwrap();

    let parents = [feature.clone(), trunk.clone()];
    let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
    let merge = outcome.target_change.clone().unwrap();
    assert_eq!(
        outcome.summary,
        format!("Started merge {merge} on {feature} and {trunk}, with conflicts")
    );

    let after = backend.open(root).unwrap();
    assert_eq!(after.working_copy, merge, "the merge is the working copy");
    let node = node_with_id(&after, &merge);
    assert_eq!(node.kind, NodeKind::WorkingCopy);
    assert_eq!(node.parents, parents);
    assert_eq!(node.description, MERGE_MESSAGE);
    assert!(node.has_conflict);
    assert!(!after.nodes.iter().any(|n| n.parents.contains(&merge)), "nothing on top of it");
    assert_eq!(after.working_copy_stands_for, None);
    let item = after
        .conflicts
        .iter()
        .find(|c| c.node_id.as_deref() == Some(merge.as_str()))
        .expect("the conflict is listed");
    assert_eq!(item.paths, ["notes.txt"]);
    let on_disk = std::fs::read_to_string(root.join("notes.txt")).unwrap();
    assert!(on_disk.contains("<<<<<<<"), "markers are in the file: {on_disk}");

    assert_eq!(after.operations[0].description, "new merge commit");
    assert_eq!(after.operations[1].id, before.operations[0].id);
    assert_workspace_fresh(root);
}

/// The first parent's bookmark moves onto the merge in the operation
/// that makes it, so reverting that one operation takes the merge away
/// and puts the bookmark and the working copy back.
#[test]
fn the_bookmark_moves_onto_the_merge_and_one_revert_puts_everything_back() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let before = backend.open(root).unwrap();
    let target_of = |snapshot: &RepoSnapshot, name: &str| {
        snapshot.bookmarks.iter().find(|b| b.name == name).unwrap().target.clone()
    };

    let parents = [feature.clone(), trunk.clone()];
    // Named twice, moved once.
    let moved = [" feature".to_owned(), "feature".to_owned()];
    let request = NewMergeRequest {
        move_bookmarks: &moved,
        ..merge_of(&parents)
    };
    let outcome = backend.new_merge_change(root, &request).unwrap();
    let merge = outcome.target_change.clone().unwrap();
    assert_eq!(
        outcome.summary,
        format!("Started merge {merge} on {feature} and {trunk}, moved feature")
    );

    let after = backend.open(root).unwrap();
    assert_eq!(target_of(&after, "feature"), merge);
    assert_eq!(node_with_id(&after, &merge).bookmarks, ["feature"]);
    assert!(node_with_id(&after, &feature).bookmarks.is_empty());
    assert_eq!(target_of(&after, "main"), trunk, "trunk's bookmark stays");
    assert_eq!(after.operations[1].id, before.operations[0].id, "one operation");
    let effects: Vec<&str> = after.operations[0]
        .effects
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert!(effects.contains(&"feature moved"), "{effects:?}");
    assert!(effects.contains(&"working copy moved"), "{effects:?}");

    let op = outcome.operation_id.unwrap();
    backend.revert_operation(root, &op).unwrap();
    let reverted = backend.open(root).unwrap();
    assert!(!reverted.nodes.iter().any(|n| n.id == merge), "the merge is gone");
    assert!(!reverted.nodes.iter().any(|n| n.parent_count > 1));
    assert_eq!(target_of(&reverted, "feature"), feature);
    assert_eq!(reverted.working_copy, before.working_copy);
    let wc = node_with_id(&reverted, &reverted.working_copy);
    assert_eq!(wc.parents, vec![feature.clone()]);
    assert!(!root.join("trunk.txt").exists(), "trunk's file is off the disk again");
    assert_workspace_fresh(root);
}

/// Several branches into one change: every parent is kept, in the
/// order they were named, whichever of them is trunk.
#[test]
fn a_merge_of_three_keeps_every_parent_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let shared = {
        let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
        node_by_description(&snapshot, "shared").id.clone()
    };
    let (side, _) = record_change(root, &backend, &shared, "side", &[("side.txt", "s\n")]);

    let parents = [trunk.clone(), side.clone(), feature.clone()];
    let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
    let merge = outcome.target_change.clone().unwrap();
    assert_eq!(
        outcome.summary,
        format!("Started merge {merge} on {trunk}, {side} and {feature}")
    );

    let after = backend.open(root).unwrap();
    let node = node_with_id(&after, &merge);
    assert_eq!(node.parents, parents);
    assert_eq!(node.parent_count, 3);
    assert!(!node.has_conflict);
    for file in ["base.txt", "feature.txt", "trunk.txt", "side.txt"] {
        assert!(root.join(file).exists(), "{file} is checked out");
    }
}

/// Parents that are in one another's history are both kept, in order,
/// as `jj new` keeps them. A branch with no commits of its own, behind
/// trunk, gets its merge commit that way.
#[test]
fn parents_in_one_anothers_history_are_both_kept() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let shared = {
        let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
        node_by_description(&snapshot, "shared").id.clone()
    };
    backend.create_bookmark(root, "stale", &shared).unwrap();

    let parents = [shared.clone(), trunk.clone()];
    let moved = ["stale".to_owned()];
    let request = NewMergeRequest {
        move_bookmarks: &moved,
        ..merge_of(&parents)
    };
    let outcome = backend.new_merge_change(root, &request).unwrap();
    let merge = outcome.target_change.clone().unwrap();

    let after = backend.open(root).unwrap();
    let node = node_with_id(&after, &merge);
    assert_eq!(node.parents, parents);
    assert_eq!(node.parent_count, 2);
    assert!(node.is_empty && !node.has_conflict);
    let stale = after.bookmarks.iter().find(|b| b.name == "stale").unwrap();
    assert_eq!(stale.target, merge);

    // The other way round: a parent the first already holds.
    let parents = [trunk, shared];
    let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
    let merge = outcome.target_change.unwrap();
    let after = backend.open(root).unwrap();
    assert_eq!(node_with_id(&after, &merge).parents, parents);
}

/// What would not be a merge, or would move a bookmark from somewhere
/// it is not, is refused before anything is made: no operation, no
/// merge, every bookmark where it was.
#[test]
fn a_merge_that_cannot_be_what_was_asked_is_refused_with_nothing_made() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let feature_commit = {
        let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
        node_with_id(&snapshot, &feature).commit_id.clone()
    };
    // A bookmark torn between the branch and trunk, as two fetches
    // can leave one.
    {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let ours = resolve_change_commit(&repo, &feature).unwrap();
        let theirs = resolve_change_commit(&repo, &trunk).unwrap();
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("torn"),
            RefTarget::from_legacy_form([], [ours.id().clone(), theirs.id().clone()]),
        );
        pollster::block_on(tx.commit("tear a bookmark")).unwrap();
    }
    let before = backend.open(root).unwrap();
    let root_id = {
        let (_workspace, repo) = backend.load_repo_at_head(root).unwrap();
        let root_commit = repo.store().root_commit().block_on();
        node_id(repo.as_ref(), &root_commit)
    };

    let refused = |parents: &[&str], bookmarks: &[&str]| {
        let parents: Vec<String> = parents.iter().map(|p| (*p).to_owned()).collect();
        let bookmarks: Vec<String> = bookmarks.iter().map(|b| (*b).to_owned()).collect();
        let request = NewMergeRequest {
            move_bookmarks: &bookmarks,
            ..merge_of(&parents)
        };
        let err = backend.new_merge_change(root, &request).unwrap_err();
        let after = backend.open(root).unwrap();
        assert_eq!(after.operations[0].id, before.operations[0].id, "{err}: recorded nothing");
        assert_eq!(after.nodes, before.nodes, "{err}: made nothing");
        assert_eq!(after.bookmarks, before.bookmarks, "{err}: moved nothing");
        err
    };
    let reason = |err: BackendError| match err {
        BackendError::MutationFailed(reason) => reason,
        other => panic!("refused another way: {other:?}"),
    };

    // Not a merge.
    assert_eq!(reason(refused(&[], &[])), "a merge needs at least two parents");
    assert_eq!(reason(refused(&[&feature], &[])), "a merge needs at least two parents");
    // The same commit twice, under one name or two.
    assert_eq!(
        reason(refused(&[&feature, &feature], &[])),
        format!("{feature} is named twice; a merge takes each parent once")
    );
    assert_eq!(
        reason(refused(&[&feature, &trunk, &feature_commit], &[])),
        format!("{feature_commit} is named twice; a merge takes each parent once")
    );
    // The root commit.
    assert_eq!(
        reason(refused(&[&feature, &root_id], &[])),
        "the root commit cannot be a parent of a merge"
    );
    // A change that is not there.
    let missing = refused(&[&feature, "kkkkkkkkkkkk"], &[]);
    assert!(matches!(missing, BackendError::ChangeMissing(_)), "got {missing:?}");

    // A bookmark that is not on the first parent is never moved
    // sideways; one that is torn, or not a bookmark here, is not moved
    // at all.
    assert_eq!(
        reason(refused(&[&feature, &trunk], &["main"])),
        format!("main is no longer on {feature}")
    );
    assert_eq!(
        reason(refused(&[&feature, &trunk], &["feature", "main"])),
        format!("main is no longer on {feature}"),
        "one bookmark that cannot move stops the ones that can"
    );
    assert_eq!(
        reason(refused(&[&feature, &trunk], &["torn"])),
        "bookmark \u{201c}torn\u{201d} is conflicted; repoint it before moving it onto a merge"
    );
    let missing = refused(&[&feature, &trunk], &["nowhere"]);
    assert!(matches!(missing, BackendError::BookmarkMissing(_)), "got {missing:?}");
}

/// A file saved just before the merge is made is not lost with the
/// working copy the merge leaves: the sync records it there first, and
/// work in progress stays in its own change, off the branch's line.
#[test]
fn a_file_saved_just_before_the_merge_stays_in_its_own_change() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let wc = backend.open(root).unwrap().working_copy;

    std::fs::write(root.join("notes.txt"), "saved in the meantime\n").unwrap();
    let parents = [feature.clone(), trunk];
    let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
    let merge = outcome.target_change.unwrap();

    let made = backend.open(root).unwrap();
    assert_eq!(node_with_id(&made, &merge).parents, parents);
    let work = node_with_id(&made, &wc);
    assert_eq!(work.kind, NodeKind::Mutable);
    assert_eq!(work.parents, vec![feature]);
    let detail = backend.change_detail(root, &wc).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, ["notes.txt"]);
    assert!(!root.join("notes.txt").exists(), "it left the disk with its change");
}

/// jj abandons the working copy it leaves only when nothing rests on
/// it. Picked as a parent, the working copy has the merge on it by the
/// time jj looks, so it stays: with its edits, or as the empty
/// undescribed commit it was.
#[test]
fn a_working_copy_picked_as_a_parent_stays_under_the_merge() {
    for edited in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
        if edited {
            std::fs::write(root.join("wip.txt"), "work in progress\n").unwrap();
        }
        let wc = backend.refresh(root).unwrap().working_copy;

        let parents = [wc.clone(), trunk.clone()];
        let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
        let merge = outcome.target_change.unwrap();

        let after = backend.open(root).unwrap();
        assert_eq!(node_with_id(&after, &merge).parents, parents);
        let kept = node_with_id(&after, &wc);
        assert_eq!(kept.kind, NodeKind::Mutable);
        assert_eq!(kept.is_empty, !edited);
        assert!(kept.description.is_empty());
        assert_eq!(kept.parents, vec![feature.clone()]);
        assert_eq!(root.join("wip.txt").exists(), edited, "the merge holds what it held");
        assert_eq!(node_with_id(&after, &after.working_copy).parents, vec![merge]);
    }
}

/// A branch whose history already has a merge of trunk in it gets the
/// next one the same way, and stays one workstream.
#[test]
fn merging_trunk_a_second_time_keeps_the_branch_one_workstream() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let moved = ["feature".to_owned()];
    let parents = [feature.clone(), trunk.clone()];
    let request = NewMergeRequest {
        move_bookmarks: &moved,
        ..merge_of(&parents)
    };
    let first_merge = backend.new_merge_change(root, &request).unwrap().target_change.unwrap();

    // Trunk moves on again.
    let files = [("later.txt", "l\n")];
    let (later, _) = record_change(root, &backend, &trunk, "trunk again", &files);
    backend.move_bookmark(root, "main", &later).unwrap();
    backend.new_change(root, &first_merge).unwrap();

    let parents = [first_merge.clone(), later.clone()];
    let request = NewMergeRequest {
        move_bookmarks: &moved,
        ..merge_of(&parents)
    };
    let second_merge = backend.new_merge_change(root, &request).unwrap().target_change.unwrap();

    let after = backend.open(root).unwrap();
    assert_eq!(node_with_id(&after, &second_merge).parents, parents);
    // Neither merge is in trunk's history, so both are still the
    // branch's own work: its line is one workstream, from the working
    // copy down to the branch's first change, and it is level with
    // trunk again.
    let active = after.workstreams.iter().find(|w| w.is_active).unwrap();
    assert_eq!(
        active.node_ids,
        [after.working_copy.clone(), second_merge.clone(), first_merge, feature]
    );
    assert_eq!(active.bookmark.as_deref(), Some("feature"));
    assert_eq!(active.behind_trunk, 0);
    let bookmark = after.bookmarks.iter().find(|b| b.name == "feature").unwrap();
    assert_eq!(bookmark.target, second_merge);
}

/// In a colocated repository git's HEAD is the working copy's parent.
/// After a clean merge that is the merge, with nothing for git to
/// report as staged or changed; after a conflicted one, the merge is
/// the working copy and HEAD is its first parent.
#[test]
fn git_head_is_a_clean_merge_and_the_first_parent_of_a_conflicted_one() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    let parents = [feature.clone(), trunk.clone()];
    let merge = backend
        .new_merge_change(root, &merge_of(&parents))
        .unwrap()
        .target_change
        .unwrap();
    assert_eq!(git(root, &["rev-parse", "HEAD"]), resolved_commit_id(root, &merge));
    assert_eq!(git(root, &["rev-parse", "HEAD^1"]), resolved_commit_id(root, &feature));
    assert_eq!(git(root, &["rev-parse", "HEAD^2"]), resolved_commit_id(root, &trunk));
    assert_eq!(git(root, &["log", "-1", "--format=%s"]), MERGE_MESSAGE);
    // (This fixture has no `.jj/.gitignore`, which the jj CLI writes.)
    let status = git(root, &["status", "--porcelain"]);
    let reported: Vec<&str> = status.lines().filter(|line| *line != "?? .jj/").collect();
    assert!(reported.is_empty(), "git has something to report: {reported:?}");

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (feature, trunk) = branch_behind_trunk(
        root,
        &backend,
        &[("notes.txt", "one\n")],
        &[("notes.txt", "ours\n")],
        &[("notes.txt", "theirs\n")],
    );
    let parents = [feature.clone(), trunk];
    let outcome = backend.new_merge_change(root, &merge_of(&parents)).unwrap();
    assert!(outcome.summary.ends_with(", with conflicts"), "{}", outcome.summary);
    assert_eq!(git(root, &["rev-parse", "HEAD"]), resolved_commit_id(root, &feature));
}

/// The whole road to the remote, against a bare one: the branch is
/// published, trunk has moved, the merge is made with the bookmark on
/// it. Push refuses it while it has no description. Described, it is
/// pushed, and the remote's branch is a merge whose first parent is
/// the tip that was published before and whose second is trunk's
/// commit.
#[test]
fn a_described_merge_is_pushed_onto_the_tip_that_was_published() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (feature, trunk) = clean_branch_behind_trunk(root, &backend);
    add_bare_origin(root, bare.path());
    let names = ["main".to_owned(), "feature".to_owned()];
    backend.push_bookmarks(root, &names, None).unwrap();
    let published = bare_branch(bare.path(), "feature").unwrap();
    let remote_trunk = bare_branch(bare.path(), "main").unwrap();
    let feature_bookmark = || bookmark_named(root, &backend, "feature");

    let parents = [feature.clone(), trunk.clone()];
    let moved = ["feature".to_owned()];
    let request = NewMergeRequest {
        description: "",
        move_bookmarks: &moved,
        ..merge_of(&parents)
    };
    let merge = backend.new_merge_change(root, &request).unwrap().target_change.unwrap();
    assert_eq!(feature_bookmark().sync, SyncState::Ahead, "the push is there to offer");
    assert!(!feature_bookmark().remote_has_unmerged);

    let err = backend
        .push_bookmarks(root, &["feature".into()], None)
        .unwrap_err();
    assert!(err.to_string().contains("has no description"), "{err}");
    assert_eq!(bare_branch(bare.path(), "feature").unwrap(), published);

    backend.describe(root, &merge, MERGE_MESSAGE).unwrap();
    backend.push_bookmarks(root, &["feature".into()], None).unwrap();
    let pushed = bare_branch(bare.path(), "feature").unwrap();
    assert_eq!(pushed, resolved_commit_id(root, &merge));
    assert_eq!(git(bare.path(), &["rev-parse", "feature^1"]), published);
    assert_eq!(git(bare.path(), &["rev-parse", "feature^2"]), remote_trunk);
    assert_eq!(git(bare.path(), &["log", "-1", "--format=%s", "feature"]), MERGE_MESSAGE);
    assert_eq!(feature_bookmark().sync, SyncState::Synced);
}

#[test]
fn a_working_copy_drag_stops_if_a_file_changed_between_press_and_release() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    build_test_repo(path);
    let backend = test_backend();
    let before = backend.open(path).unwrap();
    let target = &node_by_description(&before, "feat: first change").id;
    let op = &before.operations[0].id;
    std::fs::write(path.join("changed"), "unsaved while dragging").unwrap();
    assert!(matches!(
        backend.edit_at_operation(path, target, Some(op)),
        Err(BackendError::StalePreview)
    ));
    assert_eq!(
        backend.open(path).unwrap().working_copy,
        before.working_copy
    );
    assert_eq!(
        std::fs::read_to_string(path.join("changed")).unwrap(),
        "unsaved while dragging"
    );
}

#[test]
fn edit_moves_the_working_copy() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let old_wc = before.working_copy.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    let outcome = backend.edit_change(dir.path(), &feature_id).unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, format!("Editing {feature_id}"));
    assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.working_copy, feature_id);
    let feature = node_by_description(&after, "feat: first change");
    assert_eq!(feature.kind, NodeKind::WorkingCopy);
    // The discardable old working copy was abandoned on the way out.
    assert!(!after.nodes.iter().any(|n| n.id == old_wc));
    assert!(after.operations[0]
        .description
        .starts_with("edit commit "));
    assert_workspace_fresh(dir.path());

    // Editing the change you are already on is a no-op.
    let outcome = backend.edit_change(dir.path(), &feature_id).unwrap();
    assert!(outcome.operation_id.is_none());

    // Immutable changes refuse, like the CLI.
    let trunk_id = node_by_description(&after, "release: cut 1.0").id.clone();
    let err = backend.edit_change(dir.path(), &trunk_id).unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)));
}

#[test]
fn abandon_mid_stack_rebases_descendants_and_deletes_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();

    let outcome = backend.abandon_change(dir.path(), &feature_id).unwrap();
    assert_eq!(outcome.summary, format!("Abandoned {feature_id}"));
    assert_eq!(outcome.target_change.as_deref(), Some(trunk_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    // The change is gone; its child (the working copy) rebased onto trunk.
    assert!(!after.nodes.iter().any(|n| n.id == feature_id));
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.parents, vec![trunk_id]);
    // Its bookmark is deleted, not silently retargeted.
    assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
    assert!(after.operations[0]
        .description
        .starts_with("abandon commit "));
    let labels: Vec<&str> = after.operations[0]
        .effects
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert!(labels.contains(&"feature-a deleted"), "got {labels:?}");
    assert_workspace_fresh(dir.path());
}

#[test]
fn abandon_of_working_copy_respawns_on_parent() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    let outcome = backend.abandon_change(dir.path(), &wc_id).unwrap();
    assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    assert_ne!(after.working_copy, wc_id);
    let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
    assert_eq!(wc_node.parents, vec![feature_id]);
    assert!(wc_node.is_empty);
    assert_workspace_fresh(dir.path());
}

#[test]
fn abandon_changes_sweeps_a_chain_as_one_operation() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
    let wc_commit = before
        .nodes
        .iter()
        .find(|n| n.id == wc_id)
        .unwrap()
        .commit_id
        .clone();
    let op_count = before.operations.len();

    // Oldest-first on purpose: the op description quotes the
    // topologically newest commit regardless of call order (probed
    // against jj 0.41).
    let outcome = backend
        .abandon_changes(dir.path(), &[feature_id.clone(), wc_id.clone()])
        .unwrap();
    assert_eq!(outcome.summary, format!("Abandoned {feature_id}, {wc_id}"));
    assert_eq!(outcome.target_change.as_deref(), Some(trunk_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    assert!(!after.nodes.iter().any(|n| n.id == feature_id));
    // One operation swept the chain, described like the CLI.
    assert_eq!(after.operations.len(), op_count + 1);
    let description = &after.operations[0].description;
    let quoted = description
        .strip_prefix("abandon commit ")
        .unwrap_or_else(|| panic!("unexpected op description {description:?}"));
    assert!(quoted.starts_with(&wc_commit), "got {description:?}");
    assert!(description.ends_with(" and 1 more"), "got {description:?}");
    // The bookmark on the abandoned change is deleted, and a fresh
    // working copy respawned on the nearest surviving ancestor.
    assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
    assert_ne!(after.working_copy, wc_id);
    let wc_node = after
        .nodes
        .iter()
        .find(|n| n.id == after.working_copy)
        .unwrap();
    assert_eq!(wc_node.parents, vec![trunk_id.clone()]);
    assert_workspace_fresh(dir.path());

    // Refusals record nothing: an empty list is a stale plan, and an
    // immutable member refuses the whole sweep.
    let err = backend.abandon_changes(dir.path(), &[]).unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)));
    let err = backend
        .abandon_changes(dir.path(), std::slice::from_ref(&trunk_id))
        .unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)));
    let unchanged = backend.open(dir.path()).unwrap();
    assert_eq!(unchanged.operations.len(), op_count + 1);

    // Duplicates collapse like the CLI's revset union: the same change
    // twice is one abandon with the single-form description.
    let side_id = node_by_description(&unchanged, "wip: side experiment")
        .id
        .clone();
    let stale = backend
        .abandon_at_operation(
            dir.path(),
            std::slice::from_ref(&side_id),
            Some(&before.operations[0].id),
        )
        .unwrap_err();
    assert!(matches!(stale, BackendError::StalePreview));
    assert_eq!(
        backend.open(dir.path()).unwrap().operations,
        unchanged.operations
    );
    let outcome = backend
        .abandon_changes(dir.path(), &[side_id.clone(), side_id.clone()])
        .unwrap();
    assert_eq!(outcome.summary, format!("Abandoned {side_id}"));
    let final_snapshot = backend.open(dir.path()).unwrap();
    assert!(final_snapshot.operations[0]
        .description
        .starts_with("abandon commit "));
    assert!(!final_snapshot.operations[0].description.contains(" more"));
}

#[test]
fn squash_changes_keeps_the_root_the_tip_tree_and_all_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    build_test_repo(path);
    let backend = test_backend();
    let before = backend.open(path).unwrap();
    let root = node_by_description(&before, "feat: first change")
        .id
        .clone();
    let middle = before.working_copy;
    std::fs::write(path.join("notes"), "first").unwrap();
    backend.describe(path, &middle, "middle").unwrap();
    backend.create_bookmark(path, "middle", &middle).unwrap();
    let tip = backend
        .new_change(path, &middle)
        .unwrap()
        .target_change
        .unwrap();
    std::fs::write(path.join("notes"), "last").unwrap();
    backend.describe(path, &tip, "tip").unwrap();
    backend.create_bookmark(path, "top", &tip).unwrap();
    let stack = backend.open(path).unwrap();
    let squash = |ids: &[String], op: &str| backend.squash_changes(path, ids, Some(op));
    let ids = [tip.clone(), middle.clone()];
    let op = &stack.operations[0].id;
    assert!(squash(&ids, &before.operations[0].id).is_err());
    assert!(squash(&[tip.clone(), root.clone()], op).is_err());
    assert!(squash(&[], op).is_err());
    assert_eq!(squash(&ids, op).unwrap().target_change, Some(root.clone()));
    let after = backend.open(path).unwrap();
    assert_eq!(after.operations.len(), stack.operations.len() + 1);
    let combined = node_by_description(&after, "feat: first change\n\nmiddle\n\ntip");
    assert_eq!(combined.id, root);
    for name in ["feature-a", "middle", "top"] {
        assert!(combined.bookmarks.iter().any(|b| b == name));
    }
    assert_eq!(std::fs::read(path.join("notes")).unwrap(), b"last");
    assert_eq!(
        after
            .nodes
            .iter()
            .find(|n| n.id == after.working_copy)
            .unwrap()
            .parents,
        [root]
    );
    backend.undo(path).unwrap();
    assert_eq!(backend.open(path).unwrap().nodes, stack.nodes);
}

#[test]
fn squash_folds_change_into_parent() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
    let child_tree = file_tree(&store, &[("a.txt", "two\n"), ("b.txt", "bee\n")]);
    let child =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "fix: tweak", child_tree);
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("topic"),
        RefTarget::normal(child.id().clone()),
    );
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up squash stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let child_id = before.working_copy.clone();
    let base_id = node_by_description(&before, "feat: base work").id.clone();

    let outcome = backend.squash_change(dir.path(), &child_id).unwrap();
    assert_eq!(outcome.summary, format!("Squashed {child_id} into {base_id}"));
    assert_eq!(outcome.target_change.as_deref(), Some(base_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    // The parent now carries both descriptions and the combined content.
    let combined = node_by_description(&after, "feat: base work\n\nfix: tweak");
    assert_eq!(combined.id, base_id);
    let detail = backend.change_detail(dir.path(), &base_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["a.txt", "b.txt"]);
    // The squashed change is gone; the bookmark moved to the parent; the
    // working copy respawned as a new empty change on it.
    assert!(!after.nodes.iter().any(|n| n.id == child_id));
    let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
    assert_eq!(topic.target, base_id);
    assert_ne!(after.working_copy, child_id);
    let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
    assert_eq!(wc_node.parents, vec![base_id]);
    assert!(wc_node.is_empty);
    assert!(after.operations[0]
        .description
        .starts_with("squash commits into "));
    assert_workspace_fresh(dir.path());
}

#[test]
fn restore_file_discards_one_files_changes() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
    let child_tree = file_tree(&store, &[("a.txt", "two\n"), ("b.txt", "bee\n")]);
    let child =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "fix: tweak", child_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up restore stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let child_id = before.working_copy.clone();

    let outcome = backend.restore_file(dir.path(), &child_id, "a.txt", None).unwrap();
    assert_eq!(
        outcome.summary,
        format!("Discarded changes to a.txt in {child_id}")
    );
    assert!(outcome.operation_id.is_some());

    // Only b.txt still differs from the parent; a.txt went back to the
    // parent's content.
    let detail = backend.change_detail(dir.path(), &child_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["b.txt"]);

    // Restoring an untouched file records nothing.
    let noop = backend.restore_file(dir.path(), &child_id, "a.txt", None).unwrap();
    assert!(noop.operation_id.is_none());
    assert_workspace_fresh(dir.path());
}

#[test]
fn change_evolog_reports_the_predecessor_chain() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let feature_id = before
        .nodes
        .iter()
        .find(|n| n.description == "feat: first change")
        .unwrap()
        .id
        .clone();

    // A never-rewritten change answers just its current version, wearing
    // the operation that created it.
    let evolog = backend.change_evolog(dir.path(), &feature_id).unwrap();
    assert_eq!(evolog.id, feature_id);
    assert_eq!(evolog.entries.len(), 1);
    assert_eq!(evolog.entries[0].description, "feat: first change");
    assert_eq!(
        evolog.entries[0].op_description.as_deref(),
        Some("set up test stack")
    );
    assert!(!evolog.truncated);

    // Each rewrite stacks a version on top with its op metadata.
    backend.describe(dir.path(), &feature_id, "feat: better title").unwrap();
    let evolog = backend.change_evolog(dir.path(), &feature_id).unwrap();
    assert_eq!(evolog.entries.len(), 2);
    assert_eq!(evolog.entries[0].description, "feat: better title");
    assert!(evolog.entries[0]
        .op_description
        .as_deref()
        .unwrap()
        .starts_with("describe commit"));
    assert!(evolog.entries[0].op_id.is_some());
    assert!(!evolog.entries[0].op_timestamp.as_deref().unwrap().is_empty());
    assert_eq!(evolog.entries[1].description, "feat: first change");
    assert_ne!(evolog.entries[0].commit_id, evolog.entries[1].commit_id);

    // ("zzzzzzzz" would be the root change; pick a prefix that cannot
    // resolve in this repo instead.)
    let err = backend.change_evolog(dir.path(), "qponmlkz").unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)));
}

#[test]
fn restore_change_version_round_trips_and_undoes() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let tree = file_tree(&store, &[("notes.txt", "hello\n")]);
    let feature = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: v1", tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &feature))
        .unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up evolog stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let change_id = before.working_copy.clone();
    let original_commit = before
        .nodes
        .iter()
        .find(|n| n.id == change_id)
        .unwrap()
        .commit_id
        .clone();

    // Two rewrites: a new description, then the file's diff discarded.
    backend.describe(dir.path(), &change_id, "feat: v2").unwrap();
    backend.restore_file(dir.path(), &change_id, "notes.txt", None).unwrap();
    let evolog = backend.change_evolog(dir.path(), &change_id).unwrap();
    assert_eq!(evolog.entries.len(), 3);
    assert!(backend.change_detail(dir.path(), &change_id).unwrap().files.is_empty());

    // Restore to the original version: tree and description both return.
    let outcome = backend
        .restore_change_version(dir.path(), &change_id, &original_commit)
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!("Restored {change_id} to version {original_commit}")
    );
    let op = outcome.operation_id.clone().unwrap();
    let after = backend.open(dir.path()).unwrap();
    let node = after.nodes.iter().find(|n| n.id == change_id).unwrap();
    assert_eq!(node.description, "feat: v1");
    let paths: Vec<String> = backend
        .change_detail(dir.path(), &change_id)
        .unwrap()
        .files
        .into_iter()
        .map(|f| f.path)
        .collect();
    assert_eq!(paths, vec!["notes.txt"]);
    assert!(after.operations[0].description.starts_with("restore commit"));
    let evolog = backend.change_evolog(dir.path(), &change_id).unwrap();
    assert_eq!(evolog.entries.len(), 4);
    assert_eq!(evolog.entries[0].description, "feat: v1");

    // Restoring to what the change already carries records nothing.
    let noop = backend
        .restore_change_version(dir.path(), &change_id, &original_commit)
        .unwrap();
    assert!(noop.operation_id.is_none());

    // The op log undoes it like any other mutation.
    backend.revert_operation(dir.path(), &op).unwrap();
    let reverted = backend.open(dir.path()).unwrap();
    let node = reverted.nodes.iter().find(|n| n.id == change_id).unwrap();
    assert_eq!(node.description, "feat: v2");
    assert!(backend.change_detail(dir.path(), &change_id).unwrap().files.is_empty());
    assert_workspace_fresh(dir.path());
}

#[test]
fn restore_change_version_refuses_foreign_versions() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let feature_id = before
        .nodes
        .iter()
        .find(|n| n.description == "feat: first change")
        .unwrap()
        .id
        .clone();
    let trunk_node = before
        .nodes
        .iter()
        .find(|n| n.description == "release: cut 1.0")
        .unwrap()
        .clone();

    // Another change's commit is not a version of this one.
    let err = backend
        .restore_change_version(dir.path(), &feature_id, &trunk_node.commit_id)
        .unwrap_err();
    assert!(err.to_string().contains("not an earlier version"), "got {err}");

    // A commit id resolving to nothing refuses with the stale story.
    let err = backend
        .restore_change_version(dir.path(), &feature_id, "feedfacefeed")
        .unwrap_err();
    assert!(err.to_string().contains("no version"), "got {err}");

    // Immutable changes refuse before any version is looked up.
    let err = backend
        .restore_change_version(dir.path(), &trunk_node.id, &trunk_node.commit_id)
        .unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");

    // Nothing was recorded by any refusal.
    assert_eq!(
        backend.open(dir.path()).unwrap().operations[0].description,
        "set up test stack"
    );
}

#[test]
fn file_annotate_attributes_lines_to_their_changes() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base = write_commit_with_tree(
        &mut tx,
        vec![root_commit_id],
        "feat: base lines",
        file_tree(&store, &[("src/notes.txt", b"alpha\nbeta\ngamma\n" as &[u8])]),
    );
    let edit = write_commit_with_tree(
        &mut tx,
        vec![base.id().clone()],
        "feat: rework beta\n\nwhy: beta needed work\n",
        file_tree(
            &store,
            &[
                ("src/notes.txt", b"alpha\nbeta reworked\ngamma\ndelta\n" as &[u8]),
                ("logo.bin", b"\x00\x01\x02" as &[u8]),
            ],
        ),
    );
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &edit)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up annotate stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();
    let base_node = node_by_description(&snapshot, "feat: base lines").clone();
    let edit_node = snapshot
        .nodes
        .iter()
        .find(|n| n.description.starts_with("feat: rework beta"))
        .unwrap()
        .clone();

    // At the edited change, each line wears the change that introduced
    // it; origins list in first-appearance order and summaries are the
    // description's first line.
    let annotation = backend
        .file_annotate(dir.path(), &edit_node.id, "src/notes.txt")
        .unwrap();
    assert_eq!(annotation.id, edit_node.id);
    assert_eq!(annotation.path, "src/notes.txt");
    assert!(!annotation.truncated);
    let texts: Vec<&str> = annotation.lines.iter().map(|l| l.text.as_str()).collect();
    assert_eq!(texts, vec!["alpha", "beta reworked", "gamma", "delta"]);
    let origins: Vec<u32> = annotation.lines.iter().map(|l| l.origin).collect();
    assert_eq!(origins, vec![0, 1, 0, 1]);
    assert_eq!(annotation.origins.len(), 2);
    assert_eq!(annotation.origins[0].id, base_node.id);
    assert_eq!(annotation.origins[0].change_id, base_node.id);
    assert_eq!(annotation.origins[0].commit_id, base_node.commit_id);
    assert_eq!(annotation.origins[0].summary, "feat: base lines");
    assert_eq!(annotation.origins[0].author, "Test User");
    assert!(!annotation.origins[0].timestamp.is_empty());
    assert_eq!(annotation.origins[1].id, edit_node.id);
    assert_eq!(annotation.origins[1].summary, "feat: rework beta");

    // At the base change the file is all its own.
    let annotation = backend
        .file_annotate(dir.path(), &base_node.id, "src/notes.txt")
        .unwrap();
    assert_eq!(annotation.lines.len(), 3);
    assert_eq!(annotation.origins.len(), 1);
    assert_eq!(annotation.origins[0].id, base_node.id);
    assert!(annotation.lines.iter().all(|l| l.origin == 0));

    // Refusals: a binary file, a path absent from the tree, an invalid
    // path, and an unknown change.
    let err = backend
        .file_annotate(dir.path(), &edit_node.id, "logo.bin")
        .unwrap_err();
    assert!(err.to_string().contains("binary"), "got {err}");
    let err = backend
        .file_annotate(dir.path(), &base_node.id, "logo.bin")
        .unwrap_err();
    assert!(err.to_string().contains("does not exist"), "got {err}");
    // ".." is just an (absent) tree key — no traversal happens; an
    // absolute path fails jj-lib's validation outright.
    let err = backend
        .file_annotate(dir.path(), &edit_node.id, "../outside.txt")
        .unwrap_err();
    assert!(err.to_string().contains("does not exist"), "got {err}");
    let err = backend
        .file_annotate(dir.path(), &edit_node.id, "/etc/passwd")
        .unwrap_err();
    assert!(err.to_string().contains("not a valid repository path"), "got {err}");
    let err = backend
        .file_annotate(dir.path(), "qponmlkz", "src/notes.txt")
        .unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)), "got {err:?}");
}

#[test]
fn file_annotate_refuses_conflicted_files() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
    let err = backend
        .file_annotate(dir.path(), &theirs_id, "notes.txt")
        .unwrap_err();
    assert!(err.to_string().contains("conflicted"), "got {err}");
}

const BEFORE_RENAME: &str =
    "one\ntwo\nthree\nfour\nfive\nsix\nseven\neight\nnine\nten\neleven\ntwelve\n";

fn rename_with_edits(root: &Path, backend: &JjBackend) -> String {
    build_colocated_repo(root, backend);
    std::fs::write(root.join("file.txt"), BEFORE_RENAME).unwrap();
    let base = backend.refresh(root).unwrap().working_copy;
    backend.new_change(root, &base).unwrap();
    std::fs::rename(root.join("file.txt"), root.join("moved.txt")).unwrap();
    let edited = BEFORE_RENAME
        .replace("two\n", "two edited\n")
        .replace("eleven\n", "eleven edited\n");
    std::fs::write(root.join("moved.txt"), edited).unwrap();
    backend.refresh(root).unwrap().working_copy
}

#[test]
fn discarding_a_rename_restores_the_original_path() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let wc = rename_with_edits(root, &backend);
    let diff = backend.change_diff(root, &wc).unwrap();
    assert_eq!(diff.files[0].status, FileStatus::Renamed);
    backend.restore_file(root, &wc, "moved.txt", None).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt")).unwrap(),
        BEFORE_RENAME
    );
    assert!(!root.join("moved.txt").exists());
    assert!(backend.change_detail(root, &wc).unwrap().files.is_empty());
}

#[test]
fn splitting_a_rename_keeps_both_paths_together() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let wc = rename_with_edits(root, &backend);
    std::fs::write(root.join("other.txt"), "stay behind\n").unwrap();
    backend.refresh(root).unwrap();
    backend
        .split_change(
            root,
            &wc,
            &[SplitSelection::whole("moved.txt")],
            "move file",
        )
        .unwrap();
    let selected = backend.change_detail(root, &wc).unwrap();
    assert_eq!(selected.files.len(), 1);
    assert_eq!(selected.files[0].status, FileStatus::Renamed);
    assert_eq!(selected.files[0].renamed_from.as_deref(), Some("file.txt"));
    let remainder = backend.open(root).unwrap().working_copy;
    let rest = backend.change_detail(root, &remainder).unwrap();
    assert_eq!(rest.files.len(), 1);
    assert_eq!(rest.files[0].path, "other.txt");
}

#[test]
fn hunk_selections_on_a_rename_use_the_original_contents() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let wc = rename_with_edits(root, &backend);
    let diff = backend.change_diff(root, &wc).unwrap();
    let hunks = text_hunks(&diff, "moved.txt");
    assert_eq!(hunks.len(), 2);
    let first = hunk_coords(&hunks[0]);
    let original_edit = std::fs::read(root.join("moved.txt")).unwrap();
    let discarded = backend
        .restore_file(root, &wc, "moved.txt", Some(std::slice::from_ref(&first)))
        .unwrap();
    assert!(!root.join("file.txt").exists());
    assert_eq!(
        std::fs::read_to_string(root.join("moved.txt")).unwrap(),
        BEFORE_RENAME.replace("eleven\n", "eleven edited\n")
    );
    backend
        .revert_operation(root, &discarded.operation_id.unwrap())
        .unwrap();
    backend
        .split_change(
            root,
            &wc,
            &[SplitSelection {
                path: "moved.txt".into(),
                hunks: Some(vec![first]),
            }],
            "move and edit",
        )
        .unwrap();
    let selected = backend.change_diff(root, &wc).unwrap();
    assert_eq!(selected.files.len(), 1);
    assert_eq!(selected.files[0].status, FileStatus::Renamed);
    assert_eq!(
        line_texts(&text_hunks(&selected, "moved.txt")[0], DiffLineKind::Added),
        ["two edited"]
    );
    let remainder = backend.open(root).unwrap().working_copy;
    let diff = backend.change_diff(root, &remainder).unwrap();
    assert_eq!(diff.files.len(), 1);
    assert_eq!(diff.files[0].status, FileStatus::Modified);
    assert_eq!(
        line_texts(&text_hunks(&diff, "moved.txt")[0], DiffLineKind::Added),
        ["eleven edited"]
    );
    assert_eq!(
        std::fs::read(root.join("moved.txt")).unwrap(),
        original_edit
    );
}

#[test]
fn discarding_a_copy_preserves_independent_edits_to_its_source() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let wc = rename_with_edits(root, &backend);
    let independent = BEFORE_RENAME.replace("three\n", "independent edit\n");
    std::fs::write(root.join("file.txt"), &independent).unwrap();
    backend.refresh(root).unwrap();
    let diff = backend.change_diff(root, &wc).unwrap();
    let copy = diff.files.iter().find(|f| f.path == "moved.txt").unwrap();
    assert_eq!(copy.status, FileStatus::Copied);
    backend.restore_file(root, &wc, "moved.txt", None).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt")).unwrap(),
        independent
    );
    assert!(!root.join("moved.txt").exists());
}

#[test]
fn discarding_a_rename_preserves_files_created_under_its_old_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let wc = rename_with_edits(root, &backend);
    std::fs::create_dir(root.join("file.txt")).unwrap();
    std::fs::write(root.join("file.txt/keep"), "independent\n").unwrap();
    let before = backend.refresh(root).unwrap();
    let diff = backend.change_diff(root, &wc).unwrap();
    let moved = diff.files.iter().find(|f| f.path == "moved.txt").unwrap();
    assert_eq!(moved.status, FileStatus::Renamed);
    let error = backend
        .restore_file(root, &wc, "moved.txt", None)
        .unwrap_err();
    assert!(error.to_string().contains("file.txt/keep"), "{error}");
    assert_eq!(
        backend.open(root).unwrap().operations[0].id,
        before.operations[0].id
    );
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt/keep")).unwrap(),
        "independent\n"
    );
}

#[test]
fn a_file_moved_inside_its_old_name_can_still_be_restored() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let wc = rename_with_edits(root, &backend);
    std::fs::create_dir(root.join("file.txt")).unwrap();
    std::fs::rename(root.join("moved.txt"), root.join("file.txt/inside")).unwrap();
    backend.refresh(root).unwrap();
    backend
        .restore_file(root, &wc, "file.txt/inside", None)
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt")).unwrap(),
        BEFORE_RENAME
    );
    assert!(backend.change_detail(root, &wc).unwrap().files.is_empty());
}

#[test]
fn restore_hunks_discards_only_the_selected_hunks() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // Two edits far enough apart for two hunks at 3 context lines.
    let old_notes = "n1\nn2\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n";
    let new_notes =
        "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\neleventh changed\nn12\n";
    let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
    let child_tree = file_tree(&store, &[("notes.txt", new_notes)]);
    let child =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "two edits", child_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up hunk restore")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let child_id = before.working_copy.clone();
    let diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let hunks = text_hunks(&diff, "notes.txt").to_vec();
    assert_eq!(hunks.len(), 2);

    // Refusals record nothing: stale coordinates (the change moved
    // under the surface), an empty hunk list, and a file the change
    // never touches.
    let stale = || SplitHunk {
        old_start: 999,
        new_start: 999,
        old_lines: 1,
        new_lines: 1,
        lines: None,
    };
    let err = backend
        .restore_file(dir.path(), &child_id, "notes.txt", Some(&[stale()]))
        .unwrap_err();
    assert!(err.to_string().contains("no longer matches"), "got {err}");
    let err = backend
        .restore_file(dir.path(), &child_id, "notes.txt", Some(&[]))
        .unwrap_err();
    assert!(err.to_string().contains("no hunks selected"), "got {err}");
    let err = backend
        .restore_file(dir.path(), &child_id, "elsewhere.txt", Some(&[stale()]))
        .unwrap_err();
    assert!(err.to_string().contains("no longer matches"), "got {err}");
    assert_eq!(
        backend.open(dir.path()).unwrap().operations[0].description,
        "set up hunk restore"
    );

    // Discard only the second edit: the first stays, and the working
    // copy file on disk (this is @) loses just that hunk.
    let outcome = backend
        .restore_file(dir.path(), &child_id, "notes.txt", Some(&[hunk_coords(&hunks[1])]))
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!("Discarded 1 hunk of notes.txt in {child_id}")
    );
    assert!(outcome.operation_id.is_some());
    let after = backend.open(dir.path()).unwrap();
    assert!(after.operations[0]
        .description
        .starts_with("restore 1 hunk of notes.txt in commit "));
    let after_diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let after_hunks = text_hunks(&after_diff, "notes.txt");
    assert_eq!(after_hunks.len(), 1);
    assert_eq!(
        line_texts(&after_hunks[0], DiffLineKind::Added),
        vec!["second changed"]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n"
    );

    // Selecting every remaining hunk is the whole-file restore: the
    // file drops out of the change and the phrasing says so.
    let remaining = text_hunks(&after_diff, "notes.txt").to_vec();
    let coords: Vec<SplitHunk> = remaining.iter().map(hunk_coords).collect();
    let outcome = backend
        .restore_file(dir.path(), &child_id, "notes.txt", Some(&coords))
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!("Discarded changes to notes.txt in {child_id}")
    );
    let detail = backend.change_detail(dir.path(), &child_id).unwrap();
    assert!(detail.files.is_empty());
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        old_notes
    );
    assert_workspace_fresh(dir.path());
}

#[test]
fn duplicate_copies_a_change_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("topic"),
        RefTarget::normal(base.id().clone()),
    );
    let wc = write_commit(&mut tx, vec![base.id().clone()], "");
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up duplicate stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let original_id = node_by_description(&before, "feat: base work").id.clone();

    let outcome = backend.duplicate_change(dir.path(), &original_id).unwrap();
    let copy_id = outcome.target_change.clone().expect("copy id");
    assert_ne!(copy_id, original_id);
    assert_eq!(
        outcome.summary,
        format!("Duplicated {original_id} as {copy_id}")
    );

    // Both changes exist with the same description and parents; the
    // bookmark stays on the original.
    let after = backend.open(dir.path()).unwrap();
    let original = after.nodes.iter().find(|n| n.id == original_id).unwrap();
    let copy = after.nodes.iter().find(|n| n.id == copy_id).unwrap();
    assert_eq!(copy.description, original.description);
    assert_eq!(copy.parents, original.parents);
    assert!(copy.bookmarks.is_empty());
    assert!(original.bookmarks.contains(&"topic".to_owned()));

    // The op log undoes a duplicate: an operation that only adds a
    // head must not read as "already undone" (the merge records the
    // added head as an abandoned commit, not a view edit).
    let undone = backend
        .revert_operation(dir.path(), &outcome.operation_id.unwrap())
        .unwrap();
    assert!(undone.operation_id.is_some());
    let restored = backend.open(dir.path()).unwrap();
    assert!(!restored.nodes.iter().any(|n| n.id == copy_id));
    // No freshness assert: duplicating moves no working copy, so —
    // like a bookmark op — the recorded wc operation legitimately
    // stays one op behind (same tree ⇒ fresh at runtime).
}

#[test]
fn revert_creates_a_back_out_change_on_the_working_copy() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
    let target_tree = file_tree(&store, &[("a.txt", "one\ntwo\n")]);
    let target =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "feat: add two", target_tree);
    // A clean `jj new` on the target: the working copy carries the
    // target's tree, so the reverse diff applies without conflict.
    let wc_tree = file_tree(&store, &[("a.txt", "one\ntwo\n")]);
    let wc = write_commit_with_tree(&mut tx, vec![target.id().clone()], "", wc_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up revert stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let target_id = node_by_description(&before, "feat: add two").id.clone();

    let outcome = backend.revert_change(dir.path(), &target_id).unwrap();
    let new_id = outcome.target_change.clone().expect("back-out id");
    assert_ne!(new_id, target_id);
    assert_eq!(outcome.summary, format!("Reverted {target_id} as {new_id}"));

    // The back-out sits on `@` (which did not move), described like the
    // CLI's revert template, and its diff undoes exactly the target's.
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.working_copy, wc_id);
    let back_out = after.nodes.iter().find(|n| n.id == new_id).unwrap();
    assert_eq!(back_out.parents, vec![wc_id.clone()]);
    assert!(
        back_out.description.starts_with("Revert \"feat: add two\""),
        "got {}",
        back_out.description
    );
    assert!(back_out.description.contains("This reverts commit "));
    assert!(!back_out.has_conflict);
    let detail = backend.change_detail(dir.path(), &new_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["a.txt"]);

    // The op log undoes it: reverting the recorded operation removes
    // the back-out again.
    let undone = backend
        .revert_operation(dir.path(), &outcome.operation_id.unwrap())
        .unwrap();
    assert!(undone.operation_id.is_some());
    let restored = backend.open(dir.path()).unwrap();
    assert!(!restored.nodes.iter().any(|n| n.id == new_id));
    // No freshness assert: like duplicate, the working copy never moves,
    // so the recorded wc operation legitimately stays behind.
}

#[test]
fn revert_backs_out_what_a_merge_itself_introduced() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
    let left_tree = file_tree(&store, &[("a.txt", "one\n"), ("left.txt", "l\n")]);
    let left = write_commit_with_tree(&mut tx, vec![base.id().clone()], "feat: left", left_tree);
    let right_tree = file_tree(&store, &[("a.txt", "one\n"), ("right.txt", "r\n")]);
    let right =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "feat: right", right_tree);
    // The merge carries extra.txt beyond what its parents auto-merge
    // to, so reverting the merge must back out exactly that.
    let merge_tree = file_tree(
        &store,
        &[
            ("a.txt", "one\n"),
            ("left.txt", "l\n"),
            ("right.txt", "r\n"),
            ("extra.txt", "x\n"),
        ],
    );
    let merge = write_commit_with_tree(
        &mut tx,
        vec![left.id().clone(), right.id().clone()],
        "merge: join sides",
        merge_tree.clone(),
    );
    let wc = write_commit_with_tree(&mut tx, vec![merge.id().clone()], "", merge_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up merge revert stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let merge_id = node_by_description(&before, "merge: join sides").id.clone();

    let outcome = backend.revert_change(dir.path(), &merge_id).unwrap();
    let new_id = outcome.target_change.clone().expect("back-out id");

    // Only the merge's own contribution is backed out; what its
    // parents brought in stays.
    let back_out_detail = backend.change_detail(dir.path(), &new_id).unwrap();
    let paths: Vec<&str> = back_out_detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["extra.txt"]);
    let after = backend.open(dir.path()).unwrap();
    let back_out = after.nodes.iter().find(|n| n.id == new_id).unwrap();
    assert!(
        back_out.description.starts_with("Revert \"merge: join sides\""),
        "got {}",
        back_out.description
    );
    assert!(!back_out.has_conflict);
}

#[test]
fn absorb_sinks_edits_into_the_ancestor_that_owns_the_lines() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // The base introduces every line, so an edit to line two annotates
    // back to it; the working copy carries that edit.
    let base_tree = file_tree(&store, &[("a.txt", "one\ntwo\nthree\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base work", base_tree);
    let wc_tree = file_tree(&store, &[("a.txt", "one\nTWO\nthree\n")]);
    assert_eq!(
        absorb_lines(&base.tree(), &wc_tree, "a.txt").as_deref(),
        Some(" (L2)")
    );
    let wc = write_commit_with_tree(&mut tx, vec![base.id().clone()], "", wc_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up absorb stack")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let base_id = node_by_description(&before, "feat: base work").id.clone();

    let op = &before.operations[0].id;
    let plan = backend.preview_absorb(dir.path(), &wc_id, op).unwrap();
    assert_eq!(plan.targets.len(), 1);
    assert_eq!(plan.targets[0].id, base_id);
    assert_eq!(plan.targets[0].file_labels, ["a.txt"]);
    assert!(plan.remaining.is_empty());
    assert_eq!(
        backend.open(dir.path()).unwrap().operations,
        before.operations
    );
    let outcome = backend
        .absorb_at_operation(dir.path(), &wc_id, Some(&plan))
        .unwrap();
    assert!(outcome.summary.contains("Absorbed changes"));
    assert!(outcome.operation_id.is_some());

    // The edit lives in the base now; the fully-absorbed working copy
    // was discarded and respawned empty.
    let after = backend.open(dir.path()).unwrap();
    let detail = backend.change_detail(dir.path(), &base_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["a.txt"]);
    let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
    assert!(wc_node.is_empty);
    backend.undo(dir.path()).unwrap();
    std::fs::write(dir.path().join("new"), "unclaimed").unwrap();
    assert!(backend
        .absorb_at_operation(dir.path(), &wc_id, Some(&plan))
        .is_err());
    let refreshed = backend.open(dir.path()).unwrap();
    let partial = backend
        .preview_absorb(dir.path(), &wc_id, &refreshed.operations[0].id)
        .unwrap();
    assert_eq!(partial.remaining, ["new"]);
    backend
        .absorb_at_operation(dir.path(), &wc_id, Some(&partial))
        .unwrap();
    let remaining = backend.change_detail(dir.path(), &wc_id).unwrap().files;
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].path, "new");
    assert_workspace_fresh(dir.path());
}

#[test]
fn absorb_refuses_when_no_mutable_ancestor_claims_the_lines() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    write_repo_config(
        dir.path(),
        "revset-aliases.\"immutable_heads()\" = \"main\"\n",
    );
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();
    // The side experiment sits directly on the root: no mutable
    // ancestor exists to absorb into.
    let side = node_by_description(&snapshot, "wip: side experiment").id.clone();
    let err = backend.absorb_change(dir.path(), &side).unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)));
}

#[test]
fn squash_refuses_immutable_parents_and_merges() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();

    // "feat: first change" sits directly on trunk, which is immutable.
    let feature_id = node_by_description(&snapshot, "feat: first change").id.clone();
    let err = backend.squash_change(dir.path(), &feature_id).unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)));

    // Merge commits refuse: squashing into multiple parents is ambiguous.
    let merge_dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, merge_dir.path(), DEFAULT))
            .unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let mut tx = repo.start_transaction();
    let a = write_commit(&mut tx, vec![root_commit_id.clone()], "side a");
    let b = write_commit(&mut tx, vec![root_commit_id], "side b");
    let merge = write_commit(&mut tx, vec![a.id().clone(), b.id().clone()], "merge");
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &merge)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up merge")).unwrap();

    let backend = test_backend();
    let snapshot = backend.open(merge_dir.path()).unwrap();
    let merge_id = node_by_description(&snapshot, "merge").id.clone();
    let err = backend.squash_change(merge_dir.path(), &merge_id).unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");

    // Nothing was recorded in either repo.
    let after = backend.open(merge_dir.path()).unwrap();
    assert_eq!(after.operations[0].description, "set up merge");
}

#[test]
fn split_working_copy_carves_selected_files_off_the_bottom() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_tree = file_tree(&store, &[("a.txt", "one\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
    let mixed_tree = file_tree(
        &store,
        &[("a.txt", "two\n"), ("b.txt", "bee\n"), ("c.txt", "sea\n")],
    );
    let mixed =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed work", mixed_tree);
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("topic"),
        RefTarget::normal(mixed.id().clone()),
    );
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up split fixture")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let mixed_id = before.working_copy.clone();
    let base_id = node_by_description(&before, "feat: base").id.clone();

    let outcome = backend
        .split_change(
            dir.path(),
            &mixed_id,
            &[
                SplitSelection::whole("a.txt"),
                SplitSelection::whole("c.txt"),
            ],
            "refactor: carve a and c",
        )
        .unwrap();
    // Selection stays on the carved half, which keeps the change id.
    assert_eq!(outcome.target_change.as_deref(), Some(mixed_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    // The carved half: same change id, the new description, only the
    // selected files, sitting on the original parent.
    let carved = after.nodes.iter().find(|n| n.id == mixed_id).unwrap();
    assert_eq!(carved.description, "refactor: carve a and c");
    assert_eq!(carved.parents, vec![base_id]);
    assert_eq!(carved.kind, NodeKind::Mutable);
    let carved_files = backend.change_detail(dir.path(), &mixed_id).unwrap();
    let paths: Vec<&str> = carved_files.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["a.txt", "c.txt"]);

    // The remainder: a new change directly on top with the original
    // description, the unselected file, the bookmark, and the working
    // copy — jj's split rule.
    let remainder = node_by_description(&after, "mixed work");
    assert_ne!(remainder.id, mixed_id);
    assert_eq!(remainder.parents, vec![mixed_id.clone()]);
    assert_eq!(remainder.kind, NodeKind::WorkingCopy);
    assert_eq!(after.working_copy, remainder.id);
    assert!(remainder.bookmarks.contains(&"topic".to_owned()));
    let remainder_files = backend.change_detail(dir.path(), &remainder.id).unwrap();
    let paths: Vec<&str> = remainder_files.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["b.txt"]);

    assert_eq!(
        outcome.summary,
        format!("Split {mixed_id}: kept 2 files, the rest moved to {}", remainder.id)
    );
    assert!(after.operations[0].description.starts_with("split commit "));
    // Splitting @ leaves the same files on disk (the remainder's tree is
    // the original tree), recorded fresh at the new operation.
    assert!(dir.path().join("a.txt").exists());
    assert!(dir.path().join("b.txt").exists());
    assert_workspace_fresh(dir.path());
}

#[test]
fn split_mid_stack_rebases_descendants_onto_the_remainder() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let middle_tree = file_tree(&store, &[("a.txt", "aaa\n"), ("b.txt", "bbb\n")]);
    let middle =
        write_commit_with_tree(&mut tx, vec![root_commit_id], "mixed middle", middle_tree);
    let child_tree = file_tree(
        &store,
        &[("a.txt", "aaa\n"), ("b.txt", "bbb\n"), ("d.txt", "ddd\n")],
    );
    let child =
        write_commit_with_tree(&mut tx, vec![middle.id().clone()], "child work", child_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up mid-stack split")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let middle_id = node_by_description(&before, "mixed middle").id.clone();
    let child_id = before.working_copy.clone();

    let outcome = backend
        .split_change(dir.path(), &middle_id, &[SplitSelection::whole("b.txt")], "fix: only b")
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!(
            "Split {middle_id}: kept 1 file, the rest moved to {}",
            node_by_description(&backend.open(dir.path()).unwrap(), "mixed middle").id
        )
    );

    let after = backend.open(dir.path()).unwrap();
    let carved = after.nodes.iter().find(|n| n.id == middle_id).unwrap();
    assert_eq!(carved.description, "fix: only b");
    let remainder = node_by_description(&after, "mixed middle");
    assert_eq!(remainder.parents, vec![middle_id.clone()]);
    // The descendant rebased onto the remainder, and the working copy
    // followed it; its content is untouched.
    let child_node = after.nodes.iter().find(|n| n.id == child_id).unwrap();
    assert_eq!(child_node.parents, vec![remainder.id.clone()]);
    assert_eq!(after.working_copy, child_id);
    let child_files = backend.change_detail(dir.path(), &child_id).unwrap();
    let paths: Vec<&str> = child_files.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["d.txt"]);
    assert_workspace_fresh(dir.path());
}

#[test]
fn split_refusals_record_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();
    let tree = file_tree(&store, &[("a.txt", "aaa\n"), ("b.txt", "bbb\n")]);
    let mixed = write_commit_with_tree(&mut tx, vec![root_commit_id], "mixed", tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up split refusals")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();
    let mixed_id = snapshot.working_copy.clone();

    // A selection that changes nothing (unknown path, or no paths at
    // all) and one that covers every change are both refused — the
    // curated deviation from the CLI's warn-and-proceed.
    let err = backend
        .split_change(dir.path(), &mixed_id, &[SplitSelection::whole("zz.txt")], "x")
        .unwrap_err();
    assert!(
        err.to_string().contains("none of the selected files"),
        "got {err}"
    );
    let err = backend.split_change(dir.path(), &mixed_id, &[], "x").unwrap_err();
    assert!(
        err.to_string().contains("none of the selected files"),
        "got {err}"
    );
    let err = backend
        .split_change(
            dir.path(),
            &mixed_id,
            &[
                SplitSelection::whole("a.txt"),
                SplitSelection::whole("b.txt"),
            ],
            "x",
        )
        .unwrap_err();
    assert!(err.to_string().contains("covers every change"), "got {err}");

    // Immutable targets refuse like every mutation.
    let root_id = snapshot
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Immutable)
        .unwrap()
        .id
        .clone();
    let err = backend
        .split_change(dir.path(), &root_id, &[SplitSelection::whole("a.txt")], "x")
        .unwrap_err();
    assert!(matches!(
        err,
        BackendError::ImmutableChange(_) | BackendError::MutationFailed(_)
    ));

    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations[0].description, "set up split refusals");
}

/// Build the coordinates the split panel would send for a rendered
/// hunk — the same derivation the UI uses.
fn hunk_coords(hunk: &DiffHunk) -> SplitHunk {
    SplitHunk {
        old_start: hunk.old_start,
        new_start: hunk.new_start,
        old_lines: hunk.lines.iter().filter(|l| l.kind != DiffLineKind::Added).count() as u32,
        new_lines: hunk.lines.iter().filter(|l| l.kind != DiffLineKind::Removed).count()
            as u32,
        lines: None,
    }
}

/// The same coordinates narrowed to a line pick — what the split
/// panel's per-line checkboxes would send.
fn hunk_lines(hunk: &DiffHunk, picks: &[u32]) -> SplitHunk {
    SplitHunk {
        lines: Some(picks.to_vec()),
        ..hunk_coords(hunk)
    }
}

fn text_hunks<'a>(diff: &'a ChangeDiff, path: &str) -> &'a [DiffHunk] {
    let file = diff.files.iter().find(|f| f.path == path).unwrap();
    match &file.content {
        FileDiffContent::Text { hunks, .. } => hunks,
        other => panic!("expected text content for {path}, got {other:?}"),
    }
}

fn line_texts(hunk: &DiffHunk, kind: DiffLineKind) -> Vec<String> {
    hunk.lines
        .iter()
        .filter(|l| l.kind == kind)
        .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
        .collect()
}

#[test]
fn split_by_hunks_carves_selected_hunks_of_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // Two edits far enough apart for two hunks at 3 context lines,
    // plus a whole extra file and a binary file that stays behind.
    let old_src = "l1\nl2\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\nl11\nl12\n";
    let new_src = "l1\ntwo changed\nl3\nl4\nl5\nl6\nl7\nl8\nl9\nl10\neleven changed\nl12\n";
    let base_tree = file_tree(
        &store,
        &[("src.txt", old_src.as_bytes()), ("bin.dat", b"\x00one".as_slice())],
    );
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
    let mixed_tree = file_tree(
        &store,
        &[
            ("src.txt", new_src.as_bytes()),
            ("bin.dat", b"\x00two".as_slice()),
            ("other.txt", b"whole\n".as_slice()),
        ],
    );
    let mixed =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed work", mixed_tree);
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("topic"),
        RefTarget::normal(mixed.id().clone()),
    );
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up hunk split fixture")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let mixed_id = before.working_copy.clone();
    let diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
    let hunks = text_hunks(&diff, "src.txt");
    assert_eq!(hunks.len(), 2, "fixture edits should render as two hunks");
    let src = diff.files.iter().find(|f| f.path == "src.txt").unwrap();
    let FileDiffContent::Text { gaps, .. } = &src.content else {
        unreachable!()
    };
    assert_eq!(gaps, &["", "l6\nl7\n", ""]);

    // Hunk selection on a binary file refuses before anything runs.
    let err = backend
        .split_change(
            dir.path(),
            &mixed_id,
            &[SplitSelection {
                path: "bin.dat".to_owned(),
                hunks: Some(vec![hunk_coords(&hunks[0])]),
            }],
            "x",
        )
        .unwrap_err();
    assert!(err.to_string().contains("binary"), "got {err}");
    assert_eq!(
        backend.open(dir.path()).unwrap().operations[0].description,
        "set up hunk split fixture"
    );

    // Carve the whole extra file plus only the first hunk of src.txt.
    let outcome = backend
        .split_change(
            dir.path(),
            &mixed_id,
            &[
                SplitSelection::whole("other.txt"),
                SplitSelection {
                    path: "src.txt".to_owned(),
                    hunks: Some(vec![hunk_coords(&hunks[0])]),
                },
            ],
            "carve: other plus the first hunk",
        )
        .unwrap();
    assert_eq!(outcome.target_change.as_deref(), Some(mixed_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    let remainder = node_by_description(&after, "mixed work");
    assert_eq!(
        outcome.summary,
        format!(
            "Split {mixed_id}: kept 1 file and parts of 1 more, the rest moved to {}",
            remainder.id
        )
    );

    // The carved half: the whole file plus src.txt with only the first
    // edit applied over the parent content.
    let carved = after.nodes.iter().find(|n| n.id == mixed_id).unwrap();
    assert_eq!(carved.description, "carve: other plus the first hunk");
    let carved_detail = backend.change_detail(dir.path(), &mixed_id).unwrap();
    let paths: Vec<&str> = carved_detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["other.txt", "src.txt"]);
    let carved_diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
    let carved_hunks = text_hunks(&carved_diff, "src.txt");
    assert_eq!(carved_hunks.len(), 1);
    assert_eq!(line_texts(&carved_hunks[0], DiffLineKind::Removed), vec!["l2"]);
    assert_eq!(line_texts(&carved_hunks[0], DiffLineKind::Added), vec!["two changed"]);

    // The remainder: the second edit and the binary change, on top of
    // the carved half, with the bookmark and working copy following.
    assert_eq!(remainder.parents, vec![mixed_id.clone()]);
    assert_eq!(after.working_copy, remainder.id);
    let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
    assert_eq!(topic.target, remainder.id);
    let rem_detail = backend.change_detail(dir.path(), &remainder.id).unwrap();
    let rem_paths: Vec<&str> = rem_detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(rem_paths, vec!["bin.dat", "src.txt"]);
    let rem_diff = backend.change_diff(dir.path(), &remainder.id).unwrap();
    let rem_hunks = text_hunks(&rem_diff, "src.txt");
    assert_eq!(rem_hunks.len(), 1);
    assert_eq!(line_texts(&rem_hunks[0], DiffLineKind::Removed), vec!["l11"]);
    assert_eq!(line_texts(&rem_hunks[0], DiffLineKind::Added), vec!["eleven changed"]);

    // Nothing moved on disk: the working copy still holds every edit.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("src.txt")).unwrap(),
        new_src
    );
    assert!(after.operations[0].description.starts_with("split commit "));
    assert_workspace_fresh(dir.path());
}

#[test]
fn split_single_file_change_by_hunks() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let old_notes = "n1\nn2\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n";
    let new_notes = "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\neleventh changed\nn12\n";
    let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
    let child_tree = file_tree(&store, &[("notes.txt", new_notes)]);
    let child =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "two edits", child_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up single-file hunk split")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let child_id = before.working_copy.clone();
    let diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let hunks = text_hunks(&diff, "notes.txt");
    assert_eq!(hunks.len(), 2);

    // Refusals record nothing: stale coordinates (the change moved
    // under the panel), an empty hunk list, and a selection of every
    // hunk of the only changed file (nothing left to split off).
    let err = backend
        .split_change(
            dir.path(),
            &child_id,
            &[SplitSelection {
                path: "notes.txt".to_owned(),
                hunks: Some(vec![SplitHunk {
                    old_start: 999,
                    new_start: 999,
                    old_lines: 1,
                    new_lines: 1,
                    lines: None,
                }]),
            }],
            "x",
        )
        .unwrap_err();
    assert!(err.to_string().contains("no longer matches"), "got {err}");
    let err = backend
        .split_change(
            dir.path(),
            &child_id,
            &[SplitSelection {
                path: "notes.txt".to_owned(),
                hunks: Some(Vec::new()),
            }],
            "x",
        )
        .unwrap_err();
    assert!(err.to_string().contains("no hunks selected"), "got {err}");
    let err = backend
        .split_change(
            dir.path(),
            &child_id,
            &[SplitSelection {
                path: "notes.txt".to_owned(),
                hunks: Some(hunks.iter().map(hunk_coords).collect()),
            }],
            "x",
        )
        .unwrap_err();
    assert!(err.to_string().contains("covers every change"), "got {err}");
    assert_eq!(
        backend.open(dir.path()).unwrap().operations[0].description,
        "set up single-file hunk split"
    );

    // A one-file change is still splittable at hunk granularity —
    // the case file-level selection could never serve.
    let outcome = backend
        .split_change(
            dir.path(),
            &child_id,
            &[SplitSelection {
                path: "notes.txt".to_owned(),
                hunks: Some(vec![hunk_coords(&hunks[1])]),
            }],
            "carve: the second edit",
        )
        .unwrap();
    let after = backend.open(dir.path()).unwrap();
    let remainder = node_by_description(&after, "two edits");
    assert_eq!(
        outcome.summary,
        format!(
            "Split {child_id}: kept parts of 1 file, the rest moved to {}",
            remainder.id
        )
    );
    let carved_diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let carved_hunks = text_hunks(&carved_diff, "notes.txt");
    assert_eq!(carved_hunks.len(), 1);
    assert_eq!(
        line_texts(&carved_hunks[0], DiffLineKind::Added),
        vec!["eleventh changed"]
    );
    let rem_diff = backend.change_diff(dir.path(), &remainder.id).unwrap();
    let rem_hunks = text_hunks(&rem_diff, "notes.txt");
    assert_eq!(rem_hunks.len(), 1);
    assert_eq!(
        line_texts(&rem_hunks[0], DiffLineKind::Added),
        vec!["second changed"]
    );
    assert_eq!(after.working_copy, remainder.id);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        new_notes
    );
    assert_workspace_fresh(dir.path());
}

#[test]
fn split_by_lines_carves_single_lines_and_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // Two edits close enough to share one hunk at 3 context lines —
    // the case hunk granularity can never separate.
    let old_notes = "m1\nm2\nm3\nm4\nm5\nm6\nm7\nm8\n";
    let new_notes = "m1\ntwo changed\nm3\nfour changed\nm5\nm6\nm7\nm8\n";
    let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
    let child_tree = file_tree(&store, &[("notes.txt", new_notes)]);
    let child =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "two close edits", child_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &child)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up line split")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let child_id = before.working_copy.clone();
    let diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let hunks = text_hunks(&diff, "notes.txt").to_vec();
    assert_eq!(hunks.len(), 1, "both edits should share one hunk");
    let hunk = &hunks[0];
    let index_of = |kind: DiffLineKind, text: &str| {
        hunk.lines
            .iter()
            .position(|l| {
                l.kind == kind
                    && l.segments.iter().map(|s| s.text.as_str()).collect::<String>() == text
            })
            .unwrap() as u32
    };
    let added_two = index_of(DiffLineKind::Added, "two changed");
    let context_m1 = index_of(DiffLineKind::Context, "m1");
    let all_changed: Vec<u32> = hunk
        .lines
        .iter()
        .enumerate()
        .filter(|(_, l)| l.kind != DiffLineKind::Context)
        .map(|(i, _)| i as u32)
        .collect();

    // Refusals record nothing: a context-line pick, an out-of-range
    // pick (the change moved), an empty pick list, and picks that
    // cover every changed line of the only hunk (nothing left for
    // the remainder).
    let refusal = |picks: &[u32]| {
        backend
            .split_change(
                dir.path(),
                &child_id,
                &[SplitSelection {
                    path: "notes.txt".to_owned(),
                    hunks: Some(vec![hunk_lines(hunk, picks)]),
                }],
                "x",
            )
            .unwrap_err()
            .to_string()
    };
    assert!(refusal(&[context_m1]).contains("context line"), "{}", refusal(&[context_m1]));
    assert!(refusal(&[99]).contains("no longer matches"), "{}", refusal(&[99]));
    assert!(refusal(&[]).contains("no lines selected"), "{}", refusal(&[]));
    assert!(
        refusal(&all_changed).contains("covers every change"),
        "{}",
        refusal(&all_changed)
    );
    assert_eq!(
        backend.open(dir.path()).unwrap().operations[0].description,
        "set up line split"
    );

    // Carve a single added line out — its removed partner and the
    // whole second edit stay behind.
    let outcome = backend
        .split_change(
            dir.path(),
            &child_id,
            &[SplitSelection {
                path: "notes.txt".to_owned(),
                hunks: Some(vec![hunk_lines(hunk, &[added_two])]),
            }],
            "carve: one added line",
        )
        .unwrap();
    assert_eq!(outcome.target_change.as_deref(), Some(child_id.as_str()));
    let carved_diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let carved_hunks = text_hunks(&carved_diff, "notes.txt");
    assert_eq!(carved_hunks.len(), 1);
    assert_eq!(
        line_texts(&carved_hunks[0], DiffLineKind::Added),
        vec!["two changed"]
    );
    assert_eq!(line_texts(&carved_hunks[0], DiffLineKind::Removed), Vec::<String>::new());

    let after = backend.open(dir.path()).unwrap();
    let remainder = node_by_description(&after, "two close edits");
    let rem_diff = backend.change_diff(dir.path(), &remainder.id).unwrap();
    let rem_hunks = text_hunks(&rem_diff, "notes.txt");
    assert_eq!(
        line_texts(&rem_hunks[0], DiffLineKind::Removed),
        vec!["m2", "m4"]
    );
    assert_eq!(
        line_texts(&rem_hunks[0], DiffLineKind::Added),
        vec!["four changed"]
    );

    // Round trip: squashing the remainder back reunites the change —
    // the original two edits, byte-identical file on disk.
    backend
        .squash_into(
            dir.path(),
            &remainder.id,
            &[SplitSelection::whole("notes.txt")],
            &child_id,
        )
        .unwrap();
    let merged_diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let merged_hunks = text_hunks(&merged_diff, "notes.txt");
    assert_eq!(merged_hunks.len(), 1);
    assert_eq!(
        line_texts(&merged_hunks[0], DiffLineKind::Removed),
        vec!["m2", "m4"]
    );
    assert_eq!(
        line_texts(&merged_hunks[0], DiffLineKind::Added),
        vec!["two changed", "four changed"]
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        new_notes
    );
    assert_workspace_fresh(dir.path());
}

#[test]
fn squash_into_moves_selection_down_into_an_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let old_notes = "n1\nn2\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\nn11\nn12\n";
    let new_notes = "n1\nsecond changed\nn3\nn4\nn5\nn6\nn7\nn8\nn9\nn10\neleventh changed\nn12\n";
    let base_tree = file_tree(&store, &[("notes.txt", old_notes)]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "feat: base", base_tree);
    let mixed_tree = file_tree(
        &store,
        &[("notes.txt", new_notes), ("b.txt", "bee\n"), ("c.txt", "sea\n")],
    );
    let mixed =
        write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed work", mixed_tree);
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("topic"),
        RefTarget::normal(mixed.id().clone()),
    );
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up squash-into fixture")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let mixed_id = before.working_copy.clone();
    let base_id = node_by_description(&before, "feat: base").id.clone();
    let diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
    let hunks = text_hunks(&diff, "notes.txt");
    assert_eq!(hunks.len(), 2);

    // Move b.txt whole and only the first notes.txt hunk from the
    // working copy down into its ancestor.
    let outcome = backend
        .squash_into(
            dir.path(),
            &mixed_id,
            &[
                SplitSelection::whole("b.txt"),
                SplitSelection {
                    path: "notes.txt".to_owned(),
                    hunks: Some(vec![hunk_coords(&hunks[0])]),
                },
            ],
            &base_id,
        )
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!("Moved 1 file and parts of 1 more from {mixed_id} into {base_id}")
    );
    // A partial move keeps the selection on the source, where the next
    // piece gets peeled off.
    assert_eq!(outcome.target_change.as_deref(), Some(mixed_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    assert!(after.operations[0].description.starts_with("squash commits into "));
    // Both descriptions and the bookmark stay put on a partial move.
    assert_eq!(node_by_description(&after, "feat: base").id, base_id);
    assert_eq!(node_by_description(&after, "mixed work").id, mixed_id);
    let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
    assert_eq!(topic.target, mixed_id);

    // The destination gained the file and the chosen hunk's edit.
    let detail = backend.change_detail(dir.path(), &base_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["b.txt", "notes.txt"]);
    let base_diff = backend.change_diff(dir.path(), &base_id).unwrap();
    let base_added: Vec<String> = text_hunks(&base_diff, "notes.txt")
        .iter()
        .flat_map(|h| line_texts(h, DiffLineKind::Added))
        .collect();
    assert!(base_added.contains(&"second changed".to_owned()));
    assert!(!base_added.contains(&"eleventh changed".to_owned()));

    // The source keeps the rest; the working copy stayed on it and the
    // files on disk are untouched — the moved content still sits below.
    let detail = backend.change_detail(dir.path(), &mixed_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["c.txt", "notes.txt"]);
    let mixed_diff = backend.change_diff(dir.path(), &mixed_id).unwrap();
    let mixed_hunks = text_hunks(&mixed_diff, "notes.txt");
    assert_eq!(mixed_hunks.len(), 1);
    assert_eq!(
        line_texts(&mixed_hunks[0], DiffLineKind::Added),
        vec!["eleventh changed"]
    );
    assert_eq!(after.working_copy, mixed_id);
    assert_eq!(
        std::fs::read_to_string(dir.path().join("notes.txt")).unwrap(),
        new_notes
    );
    assert!(dir.path().join("b.txt").exists());
    assert_workspace_fresh(dir.path());
}

#[test]
fn squash_into_pulls_changes_forward_into_a_descendant() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    let base_tree = file_tree(&store, &[("f.txt", "eff\n"), ("g.txt", "gee\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base pair", base_tree);
    let top_tree = file_tree(
        &store,
        &[("f.txt", "eff\n"), ("g.txt", "gee\n"), ("t.txt", "tee\n")],
    );
    let top = write_commit_with_tree(&mut tx, vec![base.id().clone()], "top work", top_tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &top)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up forward move")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let base_id = node_by_description(&before, "base pair").id.clone();
    let top_id = before.working_copy.clone();

    // Move f.txt up into the descendant: the destination is rebased
    // onto the rewritten source first, then takes the content.
    let outcome = backend
        .squash_into(dir.path(), &base_id, &[SplitSelection::whole("f.txt")], &top_id)
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!("Moved 1 file from {base_id} into {top_id}")
    );
    assert_eq!(outcome.target_change.as_deref(), Some(base_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    let detail = backend.change_detail(dir.path(), &base_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["g.txt"]);
    let detail = backend.change_detail(dir.path(), &top_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["f.txt", "t.txt"]);
    assert_eq!(after.working_copy, top_id);
    assert_eq!(std::fs::read_to_string(dir.path().join("f.txt")).unwrap(), "eff\n");
    assert_workspace_fresh(dir.path());
}

#[test]
fn squash_into_full_selection_abandons_the_source() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();

    // A sibling destination, so "bookmarks land on the parent" is
    // distinguishable from "bookmarks follow the destination".
    let base_tree = file_tree(&store, &[("x.txt", "x\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id.clone()], "feat: base", base_tree);
    let src_tree = file_tree(&store, &[("x.txt", "x\n"), ("y.txt", "y\n")]);
    let src = write_commit_with_tree(&mut tx, vec![base.id().clone()], "src: adds y", src_tree);
    tx.repo_mut().set_local_bookmark_target(
        RefName::new("topic"),
        RefTarget::normal(src.id().clone()),
    );
    let wc = write_commit_with_tree(
        &mut tx,
        vec![src.id().clone()],
        "",
        file_tree(&store, &[("x.txt", "x\n"), ("y.txt", "y\n"), ("w.txt", "w\n")]),
    );
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &wc)).unwrap();
    let side_tree = file_tree(&store, &[("s.txt", "s\n")]);
    write_commit_with_tree(&mut tx, vec![root_commit_id], "side: dest", side_tree);
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up full squash-into")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let base_id = node_by_description(&before, "feat: base").id.clone();
    let src_id = node_by_description(&before, "src: adds y").id.clone();
    let side_id = node_by_description(&before, "side: dest").id.clone();

    let outcome = backend
        .squash_into(dir.path(), &src_id, &[SplitSelection::whole("y.txt")], &side_id)
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!(
            "Moved everything in {src_id} into {side_id}; \
             the emptied change was abandoned"
        )
    );
    // The source is gone, so the selection follows the destination.
    assert_eq!(outcome.target_change.as_deref(), Some(side_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    // The emptied source is abandoned: its child reparents onto the
    // parent, and — unlike an explicit abandon, which deletes them —
    // its bookmark moves to the parent, like the CLI.
    assert!(!after.nodes.iter().any(|n| n.id == src_id));
    let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
    assert_eq!(topic.target, base_id);
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.parents, vec![base_id]);
    assert_eq!(after.working_copy, wc_id);

    // The destination took the content and the folded description,
    // destination first — the same combining as squash_change.
    let side = node_by_description(&after, "side: dest\n\nsrc: adds y");
    assert_eq!(side.id, side_id);
    let detail = backend.change_detail(dir.path(), &side_id).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec!["s.txt", "y.txt"]);

    // The moved content left the working copy's line of history, so
    // its files updated on disk: y.txt is gone, the wc's own file stays.
    assert!(!dir.path().join("y.txt").exists());
    assert!(dir.path().join("w.txt").exists());
    assert_workspace_fresh(dir.path());
}

#[test]
fn squash_into_refusals_record_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let store = repo.store().clone();
    let mut tx = repo.start_transaction();
    let base_tree = file_tree(&store, &[("a.txt", "aaa\n")]);
    let base = write_commit_with_tree(&mut tx, vec![root_commit_id], "base", base_tree);
    let tree = file_tree(&store, &[("a.txt", "aaa\n"), ("b.txt", "bbb\n")]);
    let mixed = write_commit_with_tree(&mut tx, vec![base.id().clone()], "mixed", tree);
    pollster::block_on(tx.repo_mut().edit(WorkspaceName::DEFAULT.to_owned(), &mixed)).unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("set up squash-into refusals")).unwrap();
    check_out_working_copy(dir.path());

    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();
    let mixed_id = snapshot.working_copy.clone();
    let base_id = node_by_description(&snapshot, "base").id.clone();
    let root_id = snapshot
        .nodes
        .iter()
        .find(|n| n.kind == NodeKind::Immutable)
        .unwrap()
        .id
        .clone();

    let err = backend
        .squash_into(dir.path(), &mixed_id, &[SplitSelection::whole("b.txt")], &mixed_id)
        .unwrap_err();
    assert!(err.to_string().contains("into itself"), "got {err}");
    let err = backend
        .squash_into(dir.path(), &mixed_id, &[SplitSelection::whole("zz.txt")], &base_id)
        .unwrap_err();
    assert!(err.to_string().contains("none of the selected files"), "got {err}");
    let err = backend
        .squash_into(dir.path(), &mixed_id, &[], &base_id)
        .unwrap_err();
    assert!(err.to_string().contains("none of the selected files"), "got {err}");
    // Both ends must be mutable: the destination is rewritten too.
    let err = backend
        .squash_into(dir.path(), &mixed_id, &[SplitSelection::whole("b.txt")], &root_id)
        .unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");
    let err = backend
        .squash_into(dir.path(), &root_id, &[SplitSelection::whole("a.txt")], &mixed_id)
        .unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");
    // Stale hunk coordinates mean the change moved under the panel.
    let err = backend
        .squash_into(
            dir.path(),
            &mixed_id,
            &[SplitSelection {
                path: "b.txt".to_owned(),
                hunks: Some(vec![SplitHunk {
                    old_start: 999,
                    new_start: 999,
                    old_lines: 1,
                    new_lines: 1,
                    lines: None,
                }]),
            }],
            &base_id,
        )
        .unwrap_err();
    assert!(err.to_string().contains("no longer matches"), "got {err}");

    assert_eq!(
        backend.open(dir.path()).unwrap().operations[0].description,
        "set up squash-into refusals"
    );
}

#[test]
fn rebase_preview_sees_hidden_descendants_without_touching_the_workspace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let (ours, theirs, child) = build_conflicted_repo(root, &backend);
    backend.undo(root).unwrap();
    backend.edit_change(root, &theirs).unwrap();
    let before = backend
        .open_with(
            root,
            &SnapshotView::Custom {
                revset: format!("{theirs} | {ours}"),
            },
        )
        .unwrap();
    assert!(!before.nodes.iter().any(|node| node.id == child));
    let op = &before.operations[0].id;
    let check = |from: &str, onto: &str, stack| {
        backend
            .preview_rebase(
                root,
                op,
                &RebaseRequest::single(from, &[onto.into()], stack),
            )
            .unwrap()
            .unwrap()
    };
    let preview = check(&theirs, &ours, true);
    assert_eq!(preview.descendants, 1);
    assert!(preview.includes_working_copy);
    let swap = check(&theirs, &child, false);
    assert_eq!(swap.descendants, 1);
    assert_eq!(backend.open(root).unwrap().operations, before.operations);
    assert_eq!(
        std::fs::read_to_string(root.join("notes.txt")).unwrap(),
        "theirs\n"
    );
    std::fs::write(root.join("saved"), "after the preview").unwrap();
    assert!(matches!(
        backend.rebase_at_operation(
            root,
            &RebaseRequest::single(&theirs, std::slice::from_ref(&ours), true),
            Some(op)
        ),
        Err(BackendError::StalePreview)
    ));
    assert_eq!(
        std::fs::read_to_string(root.join("saved")).unwrap(),
        "after the preview"
    );
    backend.rebase_change(root, &theirs, &ours).unwrap();
    assert!(backend
        .preview_rebase(root, op, &RebaseRequest::single(&theirs, &[ours], true))
        .is_err());
    assert_eq!(
        backend
            .open(root)
            .unwrap()
            .nodes
            .iter()
            .filter(|n| n.has_conflict)
            .count(),
        2
    );
}

#[test]
fn rebase_insertion_checks_the_other_stack_and_undo_restores_both() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let backend = test_backend();
    let (ours, theirs, child) = build_conflicted_repo(path, &backend);
    backend.undo(path).unwrap();
    backend.edit_change(path, &child).unwrap();
    let trunk = backend.open(path).unwrap().trunk_target.unwrap();
    for (mode, dest) in [(RebaseMode::Before, &theirs), (RebaseMode::After, &trunk)] {
        let before = backend.open(path).unwrap();
        let op = &before.operations[0].id;
        let request = RebaseRequest {
            sources: vec![ours.clone()],
            destinations: vec![dest.clone()],
            mode,
        };
        let preview = backend.preview_rebase(path, op, &request).unwrap().unwrap();
        assert_eq!(preview.descendants, 2);
        assert!(preview.includes_working_copy);
        let outcome = backend
            .rebase_at_operation(path, &request, Some(op))
            .unwrap();
        assert!(outcome.summary.contains(mode.preposition()));
        let after = backend.open(path).unwrap();
        assert_eq!(after.operations.len(), before.operations.len() + 1);
        let node = |id: &str| after.nodes.iter().find(|n| n.id == id).unwrap();
        assert_eq!(node(&theirs).parents, std::slice::from_ref(&ours));
        assert!(node(&theirs).has_conflict && node(&child).has_conflict);
        assert_eq!(node(&ours).parents, std::slice::from_ref(&trunk));
        backend.undo(path).unwrap();
        assert_eq!(backend.open(path).unwrap().nodes, before.nodes);
    }
    let before = backend.open(path).unwrap();
    let request = RebaseRequest {
        sources: vec![ours],
        destinations: vec![trunk],
        mode: RebaseMode::Before,
    };
    assert!(matches!(
        backend.rebase_at_operation(path, &request, None),
        Err(BackendError::ImmutableChange(_))
    ));
    assert_eq!(backend.open(path).unwrap().operations, before.operations);
}

#[test]
fn insert_after_includes_siblings_outside_the_graph() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    build_test_repo(path);
    let backend = test_backend();
    let initial = backend.open(path).unwrap();
    backend
        .describe(path, &initial.working_copy, "keep this child")
        .unwrap();
    let trunk = initial.trunk_target.unwrap();
    let other = backend
        .new_change(path, &trunk)
        .unwrap()
        .target_change
        .unwrap();
    let before = backend.open(path).unwrap();
    let side = node_by_description(&before, "wip: side experiment")
        .id
        .clone();
    let feature = node_by_description(&before, "feat: first change")
        .id
        .clone();
    let filtered = backend
        .open_with(
            path,
            &SnapshotView::Custom {
                revset: format!("{side} | {trunk}"),
            },
        )
        .unwrap();
    assert!(!filtered.nodes.iter().any(|n| n.id == feature));
    let request = RebaseRequest {
        sources: vec![side.clone()],
        destinations: vec![trunk],
        mode: RebaseMode::After,
    };
    let op = &filtered.operations[0].id;
    let preview = backend.preview_rebase(path, op, &request).unwrap().unwrap();
    assert_eq!(preview.descendants, 3);
    backend
        .rebase_at_operation(path, &request, Some(op))
        .unwrap();
    let after = backend.open(path).unwrap();
    for id in [feature, other] {
        assert_eq!(
            after.nodes.iter().find(|n| n.id == id).unwrap().parents,
            std::slice::from_ref(&side)
        );
    }
}

#[test]
fn rebase_range_keeps_its_order_and_leaves_unselected_children_on_the_old_base() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    build_test_repo(path);
    let backend = test_backend();
    let before = backend.open(path).unwrap();
    let lower = node_by_description(&before, "feat: first change")
        .id
        .clone();
    let dest = node_by_description(&before, "wip: side experiment")
        .id
        .clone();
    let old = before.trunk_target.unwrap();
    let upper = before.working_copy;
    backend.describe(path, &upper, "upper").unwrap();
    let child = backend
        .new_change(path, &upper)
        .unwrap()
        .target_change
        .unwrap();
    let before = backend.open(path).unwrap();
    let op = &before.operations[0].id;
    let mut plan = RebaseRequest {
        sources: vec![upper.clone(), lower.clone()],
        destinations: vec![upper.clone()],
        mode: RebaseMode::Only,
    };
    assert!(backend.rebase_at_operation(path, &plan, Some(op)).is_err());
    plan.destinations = vec![dest.clone()];
    let preview = backend.preview_rebase(path, op, &plan).unwrap().unwrap();
    assert_eq!(preview.descendants, 1);
    assert!(preview.includes_working_copy);
    backend.rebase_at_operation(path, &plan, Some(op)).unwrap();
    let after = backend.open(path).unwrap();
    assert_eq!(after.operations.len(), before.operations.len() + 1);
    let parent = |id: &str| after.nodes.iter().find(|n| n.id == id).unwrap().parents[0].clone();
    assert_eq!(parent(&lower), dest);
    assert_eq!(parent(&upper), lower);
    assert_eq!(parent(&child), old);
    backend.undo(path).unwrap();
    assert_eq!(backend.open(path).unwrap().nodes, before.nodes);
}

#[test]
fn rebase_change_moves_stack_onto_destination() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let side_id = node_by_description(&before, "wip: side experiment").id.clone();

    let outcome = backend.rebase_change(dir.path(), &feature_id, &side_id).unwrap();
    assert_eq!(
        outcome.summary,
        format!("Rebased {feature_id} and 1 descendant onto {side_id}")
    );
    assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    let feature = node_by_description(&after, "feat: first change");
    assert_eq!(feature.parents, vec![side_id.clone()]);
    // The working copy followed its parent; same change, new commit.
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.parents, vec![feature_id.clone()]);
    assert_eq!(after.working_copy, wc_id);
    // The bookmark rides the rewrite: same change, so no move effect.
    let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
    assert_eq!(bookmark.target, feature_id);
    let op = &after.operations[0];
    assert!(op.description.starts_with("rebase commit "));
    assert!(op.description.ends_with(" and descendants"));
    assert!(op.effects.is_empty(), "got {:?}", op.effects);
    assert_eq!(op.id, outcome.operation_id.unwrap());
    assert_workspace_fresh(dir.path());
}

#[test]
fn rebase_allows_immutable_destinations_and_skips_in_place() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
    let side_id = node_by_description(&before, "wip: side experiment").id.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    // Rebasing onto trunk — an immutable destination — is the canonical
    // way to restack work; only the source must be mutable.
    let outcome = backend.rebase_change(dir.path(), &side_id, &trunk_id).unwrap();
    assert_eq!(outcome.summary, format!("Rebased {side_id} onto {trunk_id}"));
    let after = backend.open(dir.path()).unwrap();
    let side = node_by_description(&after, "wip: side experiment");
    assert_eq!(side.parents, vec![trunk_id.clone()]);

    // Already on the destination: like the CLI, nothing is recorded.
    let ops_before = after.operations.len();
    let outcome = backend.rebase_change(dir.path(), &feature_id, &trunk_id).unwrap();
    assert!(outcome.operation_id.is_none());
    assert_eq!(outcome.summary, format!("{feature_id} is already on {trunk_id}"));
    let unchanged = backend.open(dir.path()).unwrap();
    assert_eq!(unchanged.operations.len(), ops_before);
}

#[test]
fn rebase_refuses_immutable_sources_self_and_cycles() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();
    let wc_id = snapshot.working_copy.clone();
    let trunk_id = node_by_description(&snapshot, "release: cut 1.0").id.clone();
    let side_id = node_by_description(&snapshot, "wip: side experiment").id.clone();
    let feature_id = node_by_description(&snapshot, "feat: first change").id.clone();

    let err = backend.rebase_change(dir.path(), &trunk_id, &side_id).unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");
    let err = backend
        .rebase_change(dir.path(), &feature_id, &feature_id)
        .unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
    // The working copy descends from the feature change: a cycle.
    let err = backend.rebase_change(dir.path(), &feature_id, &wc_id).unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
    let err = backend
        .rebase_change(dir.path(), &feature_id, "kkkkkkkkkkkkkkkk")
        .unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)), "got {err:?}");

    // Nothing was recorded.
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations[0].description, "set up test stack");
}

#[test]
fn move_change_extracts_single_change() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let side_id = node_by_description(&before, "wip: side experiment").id.clone();

    // Move only the feature change onto the side stack: its descendant
    // (the working copy) stays behind, reparented onto trunk.
    let outcome = backend.move_change(dir.path(), &feature_id, &side_id).unwrap();
    assert_eq!(outcome.summary, format!("Moved {feature_id} onto {side_id}"));
    assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    let feature = node_by_description(&after, "feat: first change");
    assert_eq!(feature.parents, vec![side_id]);
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.parents, vec![trunk_id]);
    let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
    assert_eq!(bookmark.target, feature_id);
    let op = &after.operations[0];
    assert!(op.description.starts_with("rebase commit "));
    assert!(!op.description.contains("descendants"));
    assert_workspace_fresh(dir.path());
}

#[test]
fn move_change_onto_descendant_swaps_order() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    // trunk ── feature ── wc becomes trunk ── wc ── feature: moving a
    // change onto its own descendant is how adjacent changes swap.
    let outcome = backend.move_change(dir.path(), &feature_id, &wc_id).unwrap();
    assert_eq!(outcome.summary, format!("Moved {feature_id} onto {wc_id}"));

    let after = backend.open(dir.path()).unwrap();
    let feature = node_by_description(&after, "feat: first change");
    assert_eq!(feature.parents, vec![wc_id.clone()]);
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.parents, vec![trunk_id]);
    assert_eq!(after.working_copy, wc_id);
    assert_workspace_fresh(dir.path());
}

#[test]
fn move_change_already_in_place_still_extracts_descendants() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    // The feature change already sits on trunk, but a lone move still
    // reparents its descendants off it — exactly the CLI's behavior.
    let outcome = backend.move_change(dir.path(), &feature_id, &trunk_id).unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(
        outcome.summary,
        format!("Moved 1 descendant of {feature_id} onto {trunk_id}")
    );
    let after = backend.open(dir.path()).unwrap();
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.parents, vec![trunk_id.clone()]);

    // With nothing left to extract, the same move records nothing.
    let outcome = backend.move_change(dir.path(), &feature_id, &trunk_id).unwrap();
    assert!(outcome.operation_id.is_none());
    assert_workspace_fresh(dir.path());
}

#[test]
fn several_destinations_become_the_parents_in_order() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let side_id = node_by_description(&before, "wip: side experiment").id.clone();
    let rebase = |destinations: [&String; 2], with_descendants| {
        backend
            .rebase_onto_destinations(
                dir.path(),
                &feature_id,
                &destinations.map(String::clone),
                with_descendants,
            )
            .unwrap()
    };
    let parents = |id: &str| {
        let snapshot = backend.open(dir.path()).unwrap();
        (node_with_id(&snapshot, id).parents.clone(), snapshot.operations.len())
    };

    // The change keeps its parent and takes a second, in one
    // operation: it is a merge, and its descendant is still on it.
    let outcome = rebase([&trunk_id, &side_id], true);
    assert_eq!(
        outcome.summary,
        format!("Rebased {feature_id} and 1 descendant onto {trunk_id} and {side_id}")
    );
    let (merged, operations) = parents(&feature_id);
    assert_eq!(merged, [trunk_id.clone(), side_id.clone()]);
    assert_eq!(operations, before.operations.len() + 1);
    assert_eq!(parents(&wc_id).0, vec![feature_id.clone()]);

    // Moving the other side under trunk changes this merge's ancestry.
    let op = backend.open(dir.path()).unwrap().operations[0].id.clone();
    let preview = backend
        .preview_rebase(
            dir.path(),
            &op,
            &RebaseRequest::single(&side_id, std::slice::from_ref(&trunk_id), true),
        )
        .unwrap()
        .unwrap();
    assert_eq!(preview.descendants, 2);

    // The same parents in the same order: nothing to do, as in the
    // CLI. In the other order it is another merge.
    assert!(rebase([&trunk_id, &side_id], true).operation_id.is_none());
    assert_eq!(parents(&feature_id).1, operations);
    rebase([&side_id, &trunk_id], true);
    assert_eq!(parents(&feature_id).0, [side_id.clone(), trunk_id.clone()]);

    // Alone, the merge takes its new parents and its descendant stays
    // behind on the ones it had.
    let outcome = rebase([&trunk_id, &side_id], false);
    assert_eq!(
        outcome.summary,
        format!("Moved {feature_id} onto {trunk_id} and {side_id}")
    );
    assert_eq!(parents(&feature_id).0, [trunk_id.clone(), side_id.clone()]);
    assert_eq!(parents(&wc_id).0, [side_id, trunk_id]);
    assert_workspace_fresh(dir.path());
}

#[test]
fn several_destinations_that_cannot_be_a_merge_s_parents_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let side_id = node_by_description(&before, "wip: side experiment").id.clone();
    let root_id = {
        let (_workspace, repo) = backend.load_repo_at_head(dir.path()).unwrap();
        node_id(repo.as_ref(), &repo.store().root_commit().block_on())
    };
    let refused = |destinations: &[&String], with_descendants| {
        let destinations: Vec<String> = destinations.iter().map(|d| (*d).clone()).collect();
        let err = backend
            .rebase_onto_destinations(dir.path(), &feature_id, &destinations, with_descendants)
            .unwrap_err();
        let after = backend.open(dir.path()).unwrap();
        assert_eq!(after.operations[0].id, before.operations[0].id, "{err}: recorded nothing");
        match err {
            BackendError::MutationFailed(reason) => reason,
            other => panic!("refused another way: {other:?}"),
        }
    };

    assert_eq!(refused(&[], true), "a merge needs at least two parents");
    assert_eq!(
        refused(&[&side_id, &side_id], true),
        format!("{side_id} is named twice; a merge takes each parent once")
    );
    // One destination may be the root; a merge's parent may not.
    assert_eq!(
        refused(&[&side_id, &root_id], true),
        "the root commit cannot be a parent of a merge"
    );
    assert_eq!(
        refused(&[&side_id, &feature_id], false),
        format!("cannot rebase {feature_id} onto itself")
    );
    // The working copy is on the change: a cycle when it comes along.
    assert_eq!(
        refused(&[&side_id, &wc_id], true),
        format!("cannot rebase {feature_id} onto its own descendant {wc_id}")
    );
}

#[test]
fn mutations_snapshot_the_dirty_working_copy_first() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_workspace, _repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    std::fs::write(dir.path().join(".gitignore"), "ignored.txt\n").unwrap();
    std::fs::write(dir.path().join("notes.txt"), "remember this\n").unwrap();
    std::fs::write(dir.path().join("ignored.txt"), "scratch\n").unwrap();

    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let old_wc = before.working_copy.clone();

    backend.new_change(dir.path(), &old_wc).unwrap();

    let after = backend.open(dir.path()).unwrap();
    // The on-disk edits were snapshotted into the old working copy as a
    // separate operation before the new change was created on top — they
    // belong to the change the user was on, not the new empty one.
    assert_ne!(after.working_copy, old_wc);
    let old_node = after.nodes.iter().find(|n| n.id == old_wc).expect("old wc kept");
    assert!(!old_node.is_empty);
    let detail = backend.change_detail(dir.path(), &old_wc).unwrap();
    let paths: Vec<&str> = detail.files.iter().map(|f| f.path.as_str()).collect();
    assert_eq!(paths, vec![".gitignore", "notes.txt"], "ignored file stays untracked");
    let new_detail = backend.change_detail(dir.path(), &after.working_copy).unwrap();
    assert!(new_detail.files.is_empty());

    assert_eq!(after.operations[0].description, "new empty commit");
    assert_eq!(after.operations[1].description, "snapshot working copy");
    assert!(after.operations[1].is_snapshot);
    assert_workspace_fresh(dir.path());
}

#[test]
fn create_bookmark_on_mutable_and_immutable_changes() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();

    let outcome = backend.create_bookmark(dir.path(), "topic", &wc_id).unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, format!("Created topic on {wc_id}"));
    assert_eq!(outcome.target_change.as_deref(), Some(wc_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    let topic = after.bookmarks.iter().find(|b| b.name == "topic").unwrap();
    assert_eq!(topic.target, wc_id);
    assert_eq!(topic.sync, SyncState::LocalOnly);
    assert!(!topic.is_trunk);
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert!(wc_node.bookmarks.contains(&"topic".to_owned()));
    let op = &after.operations[0];
    assert!(op.description.starts_with("create bookmark topic pointing to commit "));
    let labels: Vec<&str> = op.effects.iter().map(|e| e.label.as_str()).collect();
    assert_eq!(labels, ["topic created"]);

    // Bookmarking an immutable change is allowed — nothing is rewritten.
    backend.create_bookmark(dir.path(), "release-1.0", &trunk_id).unwrap();
    let after = backend.open(dir.path()).unwrap();
    let release = after.bookmarks.iter().find(|b| b.name == "release-1.0").unwrap();
    assert_eq!(release.target, trunk_id);

    // Refusals: taken names, unusable names, unknown targets.
    let err = backend.create_bookmark(dir.path(), "topic", &wc_id).unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
    for bad in ["", "my topic", "feature@origin", "ref:name"] {
        let err = backend.create_bookmark(dir.path(), bad, &wc_id).unwrap_err();
        assert!(matches!(err, BackendError::MutationFailed(_)), "{bad:?} got {err:?}");
    }
    let err = backend
        .create_bookmark(dir.path(), "ghost", "kkkkkkkkkkkkkkkk")
        .unwrap_err();
    assert!(matches!(err, BackendError::ChangeMissing(_)));
}

#[test]
fn publish_bookmarks_share_one_undo_and_check_the_whole_batch_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    build_test_repo(path);
    let backend = test_backend();
    let before = backend.open(path).unwrap();
    let wc = &before.working_copy;
    let parent = &node_by_description(&before, "release: cut 1.0").id;
    let expected = before.operations[0].id.as_str();
    let first = ("feature".to_owned(), parent.clone());
    for bad in ["feature", "feature/x", "HEAD", "x..y", "bad@name", "-v"] {
        let targets = [first.clone(), (bad.into(), wc.clone())];
        assert!(
            backend
                .create_publish_bookmarks(path, &targets, Some(expected))
                .is_err(),
            "{bad}"
        );
        assert_eq!(backend.open(path).unwrap().operations[0].id, expected);
    }
    let good = [first, ("review/final".into(), wc.clone())];
    let outcome = backend
        .create_publish_bookmarks(path, &good, Some(expected))
        .unwrap();
    let after = backend.open(path).unwrap();
    assert_eq!(outcome.operation_id.as_ref(), Some(&after.operations[0].id));
    for (name, id) in &good {
        assert!(after
            .bookmarks
            .iter()
            .any(|b| b.name == *name && b.target == *id));
    }
    let moved = GitRemote::new("origin", "/another/destination");
    let error = backend
        .push_checked(
            path,
            &["feature".into()],
            Some("origin"),
            Some((&moved, outcome.operation_id.as_deref())),
        )
        .unwrap_err();
    assert!(error.to_string().contains("destination changed"), "{error}");
    backend.undo(path).unwrap();
    assert!(!backend
        .open(path)
        .unwrap()
        .bookmarks
        .iter()
        .any(|b| good.iter().any(|(name, _)| *name == b.name)));
    assert!(backend
        .create_publish_bookmarks(path, &good, Some(expected))
        .is_err());
}

#[test]
fn move_bookmark_reports_direction_and_noop() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let trunk_id = node_by_description(&before, "release: cut 1.0").id.clone();
    let side_id = node_by_description(&before, "wip: side experiment").id.clone();

    // feature-a starts on the feature change; the working copy is its
    // child, so this is a plain forward move.
    let outcome = backend.move_bookmark(dir.path(), "feature-a", &wc_id).unwrap();
    assert_eq!(outcome.summary, format!("Moved feature-a to {wc_id}"));
    let after = backend.open(dir.path()).unwrap();
    let bookmark = after.bookmarks.iter().find(|b| b.name == "feature-a").unwrap();
    assert_eq!(bookmark.target, wc_id);
    assert!(after.operations[0]
        .description
        .starts_with("point bookmark feature-a to commit "));
    let labels: Vec<&str> = after.operations[0]
        .effects
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert_eq!(labels, ["feature-a moved"]);

    // Backwards (to an ancestor) and sideways (to an unrelated stack)
    // are allowed; the summary names the direction.
    let outcome = backend.move_bookmark(dir.path(), "feature-a", &trunk_id).unwrap();
    assert_eq!(outcome.summary, format!("Moved feature-a backwards to {trunk_id}"));
    let outcome = backend.move_bookmark(dir.path(), "feature-a", &side_id).unwrap();
    assert_eq!(outcome.summary, format!("Moved feature-a sideways to {side_id}"));

    // Moving to where it already points records nothing.
    let outcome = backend.move_bookmark(dir.path(), "feature-a", &side_id).unwrap();
    assert!(outcome.operation_id.is_none());

    let err = backend.move_bookmark(dir.path(), "missing", &wc_id).unwrap_err();
    assert!(matches!(err, BackendError::BookmarkMissing(_)), "got {err:?}");
}

#[test]
fn rename_bookmark_keeps_target() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    let outcome = backend
        .rename_bookmark(dir.path(), "feature-a", "feature-b")
        .unwrap();
    assert_eq!(outcome.summary, "Renamed feature-a to feature-b");
    assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
    let renamed = after.bookmarks.iter().find(|b| b.name == "feature-b").unwrap();
    assert_eq!(renamed.target, feature_id);
    assert_eq!(
        after.operations[0].description,
        "rename bookmark feature-a to feature-b"
    );
    // At change granularity a rename is new-name-created, old-name-deleted.
    let labels: Vec<&str> = after.operations[0]
        .effects
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert_eq!(labels, ["feature-b created", "feature-a deleted"]);

    // Renaming over an existing name refuses; same name records nothing.
    let err = backend
        .rename_bookmark(dir.path(), "feature-b", "main")
        .unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
    let outcome = backend
        .rename_bookmark(dir.path(), "feature-b", "feature-b")
        .unwrap();
    assert!(outcome.operation_id.is_none());
    let err = backend
        .rename_bookmark(dir.path(), "feature-a", "feature-c")
        .unwrap_err();
    assert!(matches!(err, BackendError::BookmarkMissing(_)));
}

#[test]
fn delete_bookmark_removes_local() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    let outcome = backend.delete_bookmark(dir.path(), "feature-a").unwrap();
    assert_eq!(outcome.summary, "Deleted feature-a");
    assert_eq!(outcome.target_change.as_deref(), Some(feature_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    assert!(!after.bookmarks.iter().any(|b| b.name == "feature-a"));
    let feature = after.nodes.iter().find(|n| n.id == feature_id).unwrap();
    assert!(!feature.bookmarks.contains(&"feature-a".to_owned()));
    assert_eq!(after.operations[0].description, "delete bookmark feature-a");
    let labels: Vec<&str> = after.operations[0]
        .effects
        .iter()
        .map(|e| e.label.as_str())
        .collect();
    assert_eq!(labels, ["feature-a deleted"]);

    let err = backend.delete_bookmark(dir.path(), "feature-a").unwrap_err();
    assert!(matches!(err, BackendError::BookmarkMissing(_)));
}

#[test]
fn revert_backs_out_one_operation_and_reverting_the_revert_redoes() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let wc_id = before.working_copy.clone();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();

    let described = backend.describe(dir.path(), &wc_id, "wip: described").unwrap();
    let described_op = described.operation_id.unwrap();
    // A later operation on top proves revert keeps what came after.
    backend.create_bookmark(dir.path(), "topic", &feature_id).unwrap();

    let reverted = backend.revert_operation(dir.path(), &described_op).unwrap();
    // The summary quotes the reverted operation's description verbatim —
    // the same text its timeline row shows (full commit hex, like the
    // CLI's op log).
    assert!(
        reverted.summary.starts_with("Reverted \u{201c}describe commit "),
        "got {}",
        reverted.summary
    );
    assert_eq!(reverted.target_change.as_deref(), Some(wc_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.description, "", "describe backed out");
    assert!(
        after.bookmarks.iter().any(|b| b.name == "topic"),
        "the later operation stays"
    );
    assert!(after.operations[0].description.starts_with("revert operation "));
    assert_eq!(after.operations[0].id, reverted.operation_id.clone().unwrap());

    // Reverting it again: the inverse is already in, nothing to record.
    let again = backend.revert_operation(dir.path(), &described_op).unwrap();
    assert!(again.operation_id.is_none());
    assert!(again.summary.ends_with("is already undone"), "got {}", again.summary);

    // Reverting the revert is redo.
    let redone = backend
        .revert_operation(dir.path(), &reverted.operation_id.unwrap())
        .unwrap();
    assert!(redone.operation_id.is_some());
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(
        after.nodes.iter().find(|n| n.id == wc_id).unwrap().description,
        "wip: described"
    );

    assert_workspace_fresh(dir.path());
}

#[test]
fn restore_rewinds_every_later_operation_and_checks_out_the_working_copy() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let baseline_op = before.operations[0].id.clone();
    assert_eq!(before.operations[0].description, "set up test stack");
    let wc_id = before.working_copy.clone();

    // Three later operations: a working-copy snapshot of an on-disk
    // edit, a describe, and a bookmark.
    std::fs::write(dir.path().join("notes.txt"), "draft\n").unwrap();
    backend.describe(dir.path(), &wc_id, "wip: described").unwrap();
    backend.create_bookmark(dir.path(), "topic", &wc_id).unwrap();

    let restored = backend.restore_operation(dir.path(), &baseline_op).unwrap();
    assert_eq!(restored.summary, "Restored to \u{201c}set up test stack\u{201d}");
    assert_eq!(restored.target_change.as_deref(), Some(wc_id.as_str()));

    let after = backend.open(dir.path()).unwrap();
    let wc_node = after.nodes.iter().find(|n| n.id == wc_id).unwrap();
    assert_eq!(wc_node.description, "");
    assert!(wc_node.is_empty, "the snapshotted edit unwound too");
    assert!(!after.bookmarks.iter().any(|b| b.name == "topic"));
    assert!(after.operations[0].description.starts_with("restore to operation "));
    // The restored working copy is checked out: the tracked file left
    // the tree, so it leaves the disk.
    assert!(!dir.path().join("notes.txt").exists());
    assert_workspace_fresh(dir.path());

    // Restoring to where the repo already stands records nothing.
    let current_op = after.operations[0].id.clone();
    let noop = backend.restore_operation(dir.path(), &current_op).unwrap();
    assert!(noop.operation_id.is_none());
    assert_eq!(noop.summary, "The repo is already in this state");

    let err = backend
        .restore_operation(dir.path(), "feedfacefeed")
        .unwrap_err();
    assert!(matches!(err, BackendError::OperationMissing(_)), "got {err:?}");
}

#[test]
fn undo_and_redo_walk_the_clis_stacks() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let wc_id = backend.open(dir.path()).unwrap().working_copy;
    // The head operation's id and description, as the CLI reads them.
    let head = || {
        let (_, repo) = backend.load_repo_at_head(dir.path()).unwrap();
        let description = repo.operation().metadata().description.clone();
        (repo.op_id().hex(), description)
    };
    let wc_description = || {
        let snapshot = backend.open(dir.path()).unwrap();
        let wc = snapshot.nodes.iter().find(|n| n.id == wc_id).unwrap();
        wc.description.clone()
    };
    let (start, _) = head();
    backend.describe(dir.path(), &wc_id, "one").unwrap();
    let (one, one_label) = head();
    backend.describe(dir.path(), &wc_id, "two").unwrap();
    let (two, two_label) = head();

    // Each undo goes one further back.
    let undone = backend.undo(dir.path()).unwrap();
    assert_eq!(undone.summary, format!("Undid \u{201c}{two_label}\u{201d}"));
    assert_eq!(wc_description(), "one");
    let (first_undo, recorded) = head();
    assert_eq!(recorded, format!("undo: restore to operation {one}"));
    backend.undo(dir.path()).unwrap();
    assert_eq!(wc_description(), "");
    assert_eq!(head().1, format!("undo: restore to operation {start}"));

    // Redo comes forward the same way, one undo at a time, and then
    // has nothing left.
    let redone = backend.redo(dir.path()).unwrap();
    assert_eq!(redone.summary, format!("Redid \u{201c}{one_label}\u{201d}"));
    assert_eq!(wc_description(), "one");
    assert_eq!(head().1, format!("redo: restore to operation {first_undo}"));
    backend.redo(dir.path()).unwrap();
    assert_eq!(wc_description(), "two");
    assert_eq!(head().1, format!("redo: restore to operation {two}"));
    let nothing = backend.redo(dir.path()).unwrap();
    assert_eq!(nothing.operation_id, None);
    assert_eq!(nothing.summary, "Nothing to redo");
    assert_workspace_fresh(dir.path());
}

#[test]
fn undo_and_redo_refuse_another_workspaces_operation() {
    use jj_lib::local_working_copy::LocalWorkingCopyFactory;

    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let second = tempfile::tempdir().unwrap();
    let (workspace, repo) = backend.load_repo_at_head(dir.path()).unwrap();
    pollster::block_on(Workspace::init_workspace_with_existing_repo(
        second.path(),
        workspace.repo_path(),
        &repo,
        &LocalWorkingCopyFactory {},
        WorkspaceName::new("second").to_owned(),
        Some(DEFAULT),
    ))
    .unwrap();
    let theirs = backend.open(second.path()).unwrap().working_copy;
    backend.describe(second.path(), &theirs, "theirs").unwrap();
    let head = || backend.load_repo_at_head(dir.path()).unwrap().1.op_id().clone();
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(snapshot.operations[0].workspace.as_deref(), Some("second"));
    let before = head();

    let err = backend.undo(dir.path()).unwrap_err();
    assert!(err.to_string().contains("performed in workspace second"), "{err}");
    assert_eq!(head(), before, "a refusal records nothing");
    backend.undo(second.path()).unwrap();
    let err = backend.redo(dir.path()).unwrap_err();
    assert!(
        matches!(err, BackendError::OtherWorkspace { verb: "redo", ref workspace, .. } if workspace == "second"),
        "{err}"
    );
    backend.redo(second.path()).unwrap();
}

#[test]
fn revert_refuses_root_and_merge_operations() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();

    let root_op = snapshot
        .operations
        .iter()
        .find(|op| op.id.chars().all(|c| c == '0'))
        .expect("root operation within the op cap");
    let err = backend.revert_operation(dir.path(), &root_op.id).unwrap_err();
    assert!(
        err.to_string().contains("root operation"),
        "got {err:?}"
    );

    // Two transactions committed off the same operation leave two op
    // heads; the next load merges them into a multi-parent operation,
    // which has no single inverse.
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        dir.path(),
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let root_commit_id = repo.store().root_commit_id().clone();
    let mut tx1 = repo.start_transaction();
    write_commit(&mut tx1, vec![root_commit_id.clone()], "concurrent a");
    pollster::block_on(tx1.commit("concurrent op a")).unwrap();
    let mut tx2 = repo.start_transaction();
    write_commit(&mut tx2, vec![root_commit_id], "concurrent b");
    pollster::block_on(tx2.commit("concurrent op b")).unwrap();

    let merged = backend.open(dir.path()).unwrap();
    let head_op = &merged.operations[0];
    let err = backend.revert_operation(dir.path(), &head_op.id).unwrap_err();
    assert!(
        err.to_string().contains("merges concurrent operations"),
        "got {err:?}"
    );
}

/// Rewrites the side commit in two concurrent operations — the classic
/// way divergence happens (two clients rewriting the same change) — and
/// returns the shared change id the copies display.
fn diverge_side_commit(root: &Path) -> String {
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        root,
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let snapshot = test_backend().open(root).unwrap();
    let side_id = node_by_description(&snapshot, "wip: side experiment").id.clone();
    let side = resolve_change_commit(&repo, &side_id).unwrap();

    for (text, op) in [
        ("wip: side experiment (tuned)", "describe side one way"),
        ("wip: side experiment (rewritten)", "describe side the other way"),
    ] {
        let mut tx = repo.start_transaction();
        pollster::block_on(
            tx.repo_mut().rewrite_commit(&side).block_on().set_description(text).write(),
        )
        .unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit(op)).unwrap();
    }
    side_id
}

#[test]
fn divergent_change_surfaces_and_is_addressed_by_commit_id() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let change_id = diverge_side_commit(dir.path());

    // Both visible copies render, sharing the change id but each keyed
    // by its own forward-hex commit id, so every node id stays unique.
    let snapshot = backend.open(dir.path()).unwrap();
    let copies: Vec<&GraphNode> = snapshot.nodes.iter().filter(|n| n.is_divergent).collect();
    assert_eq!(copies.len(), 2, "both copies drawn");
    let (a, b) = (copies[0], copies[1]);
    assert_eq!(a.change_id, change_id);
    assert_eq!(b.change_id, change_id);
    assert_ne!(a.id, b.id);
    for copy in &copies {
        assert_eq!(copy.id, copy.commit_id, "divergent nodes key by commit id");
        assert!(copy.id.chars().all(|c| c.is_ascii_hexdigit()));
        // Both copies are the user's own: this divergence is theirs
        // to resolve, unlike a copy someone else's branch keeps.
        assert!(!copy.old_copies_held && copy.diverged_here());
    }
    // Everything else keeps the change-id key.
    let wc = snapshot
        .nodes
        .iter()
        .find(|n| n.id == snapshot.working_copy)
        .unwrap();
    assert!(!wc.is_divergent);
    assert_eq!(wc.id, wc.change_id);

    // Each copy is separately inspectable through its commit id.
    let diff = backend.change_diff(dir.path(), &a.id).unwrap();
    assert_eq!(diff.id, a.id);

    // Mutating by change id is ambiguous and refused; an explicit
    // commit id picks one side, and the outcome follows the rewritten
    // copy (its node id changed with the rewrite).
    let err = backend.describe(dir.path(), &change_id, "pick me").unwrap_err();
    assert!(err.to_string().contains("divergent"), "got {err:?}");
    let outcome = backend
        .describe(dir.path(), &a.id, "wip: side experiment (kept)")
        .unwrap();
    let after = backend.open(dir.path()).unwrap();
    let target = outcome.target_change.unwrap();
    let kept = after
        .nodes
        .iter()
        .find(|n| n.id == target)
        .expect("selection follows the rewritten copy");
    assert!(kept.is_divergent, "still two visible copies");
    assert_eq!(kept.description, "wip: side experiment (kept)");

    // The rewritten-away commit id refuses mutations (a stale click
    // must not resurrect a hidden commit and widen the divergence),
    // while the read path still serves it, like `jj show`.
    let err = backend.describe(dir.path(), &a.id, "too late").unwrap_err();
    assert!(err.to_string().contains("rewritten"), "got {err:?}");
    assert!(backend.change_diff(dir.path(), &a.id).is_ok());

    // Keep both by assigning just the selected commit a new change ID.
    let separate = |op: &str, id: &str| backend.edit_metadata(
        dir.path(), id, MetadataEdit::SeparateCopy { operation: op });
    assert!(separate(&snapshot.operations[0].id, &kept.id).is_err());
    let op = &after.operations[0].id;
    assert!(separate(op, &wc.id).is_err());
    let distinct = separate(op, &kept.id).unwrap().target_change.unwrap();
    let split = backend.open(dir.path()).unwrap();
    assert_eq!(split.nodes.len(), after.nodes.len());
    assert!(!split.nodes.iter().any(|n| n.is_divergent));
    assert_ne!(distinct, change_id);
    assert_eq!(
        node_by_description(&split, &kept.description).change_id,
        distinct
    );
    let other = split.nodes.iter().find(|n| n.id == change_id).unwrap();
    assert_eq!(other.commit_id, b.commit_id);
    backend.undo(dir.path()).unwrap();
    assert_eq!(backend.open(dir.path()).unwrap().nodes, after.nodes);

    // Abandoning the copy not wanted resolves the divergence: one
    // visible commit again, keyed by its change id.
    backend.abandon_change(dir.path(), &b.id).unwrap();
    let resolved = backend.open(dir.path()).unwrap();
    assert!(!resolved.nodes.iter().any(|n| n.is_divergent));
    let survivor = node_by_description(&resolved, "wip: side experiment (kept)");
    assert_eq!(survivor.id, change_id);
    assert_eq!(survivor.change_id, change_id);
}

/// Conflicts carry their file paths: the conflicted change lists the
/// tree's unresolved entries, and a child that never touched the file
/// inherits the same path even though its own diff has nothing to show.
#[test]
fn conflicted_changes_list_their_paths() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (ours_id, theirs_id, child_id) = build_conflicted_repo(dir.path(), &backend);
    let after = backend.open(dir.path()).unwrap();
    let by_node = |id: &str| {
        after
            .conflicts
            .iter()
            .find(|c| c.node_id.as_deref() == Some(id))
            .unwrap_or_else(|| panic!("conflict item for {id}"))
    };
    let theirs_item = by_node(&theirs_id);
    assert_eq!(theirs_item.kind, ConflictKind::File);
    assert_eq!(theirs_item.paths, vec!["notes.txt"]);
    assert_eq!(theirs_item.more_paths, 0);
    assert!(theirs_item.summary.contains("feat: theirs"), "got {}", theirs_item.summary);

    // The child never touched notes.txt — its parent-relative diff has
    // no entry for it — but its tree carries the unresolved conflict,
    // so the diff appends the file as a conflict-section entry.
    let child_item = by_node(&child_id);
    assert_eq!(child_item.paths, vec!["notes.txt"]);
    assert!(theirs_item.inherited.is_empty());
    assert_eq!(child_item.inherited["notes.txt"], theirs_id);
    let child_diff = backend.change_diff(dir.path(), &child_id).unwrap();
    let appended = child_diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert!(appended.has_conflict);
    assert!(matches!(appended.content, FileDiffContent::Conflict { .. }));
    // The file list agrees with the diff, and the file the child
    // actually changes keeps its ordinary text diff.
    let child_detail = backend.change_detail(dir.path(), &child_id).unwrap();
    assert!(child_detail
        .files
        .iter()
        .map(|f| &f.path)
        .eq(child_diff.files.iter().map(|f| &f.path)));
    assert_eq!(child_diff.files.len(), 2);
    let listed = child_detail.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert!(listed.has_conflict);
    assert_eq!(listed.status, FileStatus::Modified);
    let readme = child_diff.files.iter().find(|f| f.path == "README.md").unwrap();
    assert!(matches!(readme.content, FileDiffContent::Text { .. }));
    for id in [&theirs_id, &child_id] {
        assert!(after.nodes.iter().find(|n| &n.id == id).unwrap().has_conflict);
    }
    assert!(!after.nodes.iter().find(|n| n.id == ours_id).unwrap().has_conflict);
}

/// The diff pane's conflict rendering: a conflicted file arrives as
/// structural sections, each region showing every side as its diff
/// from the base — what the take verbs call ours (side #1) and theirs
/// (side #2).
#[test]
fn change_diff_renders_conflict_sections_for_both_sides() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);

    let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
    let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert!(file.has_conflict);
    let FileDiffContent::Conflict {
        sections,
        truncated,
        ..
    } = &file.content
    else {
        panic!("expected conflict content, got {:?}", file.content);
    };
    assert!(!truncated);
    assert_eq!(sections.len(), 1, "one region, no resolved runs: {sections:?}");
    let ConflictSection::Region { sides } = &sections[0] else {
        panic!("expected a region, got {:?}", sections[0]);
    };
    assert_eq!(sides.len(), 2);
    let texts = |side: &ConflictSideDiff| -> Vec<(DiffLineKind, String)> {
        side.lines
            .iter()
            .map(|l| (l.kind, l.segments.iter().map(|s| s.text.as_str()).collect()))
            .collect()
    };
    // Side #1 is the rebase destination ("ours"), side #2 the rebased
    // revision ("theirs") — both read against the one base.
    assert_eq!(
        texts(&sides[0]),
        vec![
            (DiffLineKind::Removed, "base".to_owned()),
            (DiffLineKind::Added, "ours".to_owned())
        ]
    );
    assert_eq!(
        texts(&sides[1]),
        vec![
            (DiffLineKind::Removed, "base".to_owned()),
            (DiffLineKind::Added, "theirs".to_owned())
        ]
    );
}

/// Long resolved runs around a conflict region trim to diff context
/// with elision bands, so a big file with one conflict stays readable.
#[test]
fn conflict_sections_trim_resolved_context() {
    let dir = tempfile::tempdir().unwrap();
    // Twelve lines with one contested line in the middle: five resolved
    // above the region, six below.
    let numbered = |mid: &str| -> String {
        let mut s = String::new();
        for i in 1..=5 {
            s.push_str(&format!("l{i:02}\n"));
        }
        s.push_str(mid);
        s.push('\n');
        s.push_str("l07\nl08\nl09\nl10\r\n\nl12");
        s
    };
    let backend = test_backend();
    let (_, theirs_id, _) = conflicting_notes(
        dir.path(),
        &backend,
        &numbered("mid"),
        &numbered("ours-mid"),
        &numbered("theirs-mid"),
    );
    let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
    let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
    let FileDiffContent::Conflict { sections, .. } = &file.content else {
        panic!("expected conflict content, got {:?}", file.content);
    };
    let shape: Vec<String> = sections
        .iter()
        .map(|s| match s {
            ConflictSection::Resolved { lines } => format!("resolved:{}", lines.len()),
            ConflictSection::Elided { lines, .. } => format!("elided:{lines}"),
            ConflictSection::Region { sides } => format!("region:{}", sides.len()),
        })
        .collect();
    assert_eq!(
        shape,
        vec!["elided:2", "resolved:3", "region:2", "resolved:3", "elided:3"],
    );
    let ConflictSection::Elided { text, .. } = &sections[0] else { unreachable!() };
    assert_eq!(text, "l01\nl02\n");
    let ConflictSection::Elided { text, .. } = &sections[4] else {
        unreachable!()
    };
    assert_eq!(text, "l10\r\n\nl12");
    // The kept context is the run's region-facing flank.
    let ConflictSection::Resolved { lines } = &sections[1] else { unreachable!() };
    let texts: Vec<String> = lines
        .iter()
        .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
        .collect();
    assert_eq!(texts, vec!["l03", "l04", "l05"]);
}

#[test]
fn a_single_oversized_conflict_region_is_not_shown_or_actionable() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let big = "incoming\n".repeat(MAX_DIFF_TOTAL_LINES);
    let (_, id, _) = conflicting_notes(dir.path(), &backend, "base\n", "ours\n", &big);
    let diff = backend.change_diff(dir.path(), &id).unwrap();
    let FileDiffContent::Conflict {
        sections,
        truncated,
        revision,
    } = &diff.files[0].content
    else {
        panic!("expected a conflict");
    };
    assert!(*truncated);
    assert!(sections.is_empty());
    assert!(revision.is_none());
}

fn three_sided_notes(root: &Path, backend: &JjBackend) -> (String, String) {
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, root, DEFAULT)).unwrap();
    let store = repo.store().clone();
    let root_commit_id = store.root_commit_id().clone();
    let mut tx = repo.start_transaction();
    let base = write_commit_with_tree(
        &mut tx,
        vec![root_commit_id],
        "base: shared notes",
        file_tree(&store, &[("notes.txt", "base\n")]),
    );
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(base.id().clone()));
    for (name, content) in [("a", "a\n"), ("b", "b\n"), ("c", "c\n")] {
        write_commit_with_tree(
            &mut tx,
            vec![base.id().clone()],
            &format!("feat: {name}"),
            file_tree(&store, &[("notes.txt", content)]),
        );
    }
    pollster::block_on(tx.commit("set up three siblings")).unwrap();
    let snap = backend.open(root).unwrap();
    let a_id = node_by_description(&snap, "feat: a").id.clone();
    let b_id = node_by_description(&snap, "feat: b").id.clone();
    let c_id = node_by_description(&snap, "feat: c").id.clone();
    backend.rebase_change(root, &b_id, &a_id).unwrap();
    backend.rebase_change(root, &c_id, &b_id).unwrap();

    (a_id, c_id)
}

#[test]
fn resolve_regions_can_pick_the_third_side() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_, c_id) = three_sided_notes(dir.path(), &backend);
    let diff = backend.change_diff(dir.path(), &c_id).unwrap();
    let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
    let FileDiffContent::Conflict {
        sections,
        revision: Some(revision),
        ..
    } = &file.content
    else {
        panic!("expected conflict content, got {:?}", file.content);
    };
    let [ConflictSection::Region { sides }] = sections.as_slice() else {
        panic!()
    };
    assert_eq!(sides.len(), 3);
    let apply = |choice| {
        backend.resolve_regions(dir.path(), &c_id, "notes.txt", revision, &[Some(choice)])
    };
    assert!(apply(RegionChoice::Both).is_err());
    assert!(apply(RegionChoice::Base).is_err());
    apply(RegionChoice::Side(2)).unwrap();
    assert!(!backend.change_diff(dir.path(), &c_id).unwrap().files[0].has_conflict);
}

/// A bookmark moved to different targets in concurrent operations
/// resolves to multiple candidates; the inbox item names them all and
/// the bookmark list keeps an entry parked on the first.
#[test]
fn conflicted_bookmark_lists_its_candidate_targets() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let before = backend.open(dir.path()).unwrap();
    let feature_id = node_by_description(&before, "feat: first change").id.clone();
    let side_id = node_by_description(&before, "wip: side experiment").id.clone();

    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        dir.path(),
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let feature = resolve_change_commit(&repo, &feature_id).unwrap();
    let side = resolve_change_commit(&repo, &side_id).unwrap();
    for (commit, op) in [(&feature, "point release at feature"), (&side, "point release at side")]
    {
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("release"),
            RefTarget::normal(commit.id().clone()),
        );
        pollster::block_on(tx.commit(op)).unwrap();
    }

    backend.open(dir.path()).unwrap();
    // Tracking one of the two targets does not put the bookmark in sync.
    let release = RefName::new("release");
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let first = repo
        .view()
        .get_local_bookmark(release)
        .present_adds()
        .next()
        .unwrap();
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_remote_bookmark(
        release.to_remote_symbol(RemoteName::new("origin")),
        jj_lib::op_store::RemoteRef {
            target: RefTarget::normal(first.clone()),
            state: RemoteRefState::Tracked,
        },
    );
    pollster::block_on(tx.commit("track one side")).unwrap();
    let merged = backend.open(dir.path()).unwrap();
    let local = merged
        .bookmarks
        .iter()
        .find(|b| b.name == "release" && b.is_local)
        .unwrap();
    assert_eq!(local.sync, SyncState::Diverged);
    let item = merged
        .conflicts
        .iter()
        .find(|c| c.kind == ConflictKind::Bookmark)
        .expect("bookmark conflict surfaced");
    assert_eq!(item.id, "bookmark-release");
    assert!(item.summary.contains("release"), "got {}", item.summary);
    let mut targets = item.targets.clone();
    targets.sort();
    let mut expected = vec![feature_id, side_id];
    expected.sort();
    assert_eq!(targets, expected);
    let bookmark = merged.bookmarks.iter().find(|b| b.name == "release").unwrap();
    assert!(item.targets.contains(&bookmark.target));

    let choose = |id: &str| backend.move_bookmark_at_operation(
        dir.path(), item.bookmark_name().unwrap(), id, Some(&merged.operations[0].id),
    );
    let moved = choose(&bookmark.target).unwrap();
    assert!(choose(&item.targets[1])
        .unwrap_err()
        .to_string()
        .contains("changed"));
    let resolved = backend.open(dir.path()).unwrap();
    assert!(!resolved.conflicts.iter().any(|c| c.id == item.id));
    assert_eq!(
        resolved
            .bookmarks
            .iter()
            .find(|b| b.name == "release")
            .unwrap()
            .target,
        bookmark.target
    );
    backend
        .revert_operation(dir.path(), moved.operation_id.as_deref().unwrap())
        .unwrap();
    assert!(backend.open(dir.path()).unwrap().conflicts.contains(item));
}

#[test]
fn repo_config_overrides_immutable_heads() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    // Pin the feature bookmark immutable, like a team config would for
    // release branches. Its ancestors (trunk) become immutable with it.
    write_repo_config(
        dir.path(),
        "[revset-aliases]\n'immutable_heads()' = 'bookmarks(exact:\"feature-a\")'\n",
    );
    let backend = test_backend();
    let snapshot = backend.open(dir.path()).unwrap();

    assert_eq!(
        node_by_description(&snapshot, "feat: first change").kind,
        NodeKind::Immutable
    );
    assert_eq!(
        node_by_description(&snapshot, "release: cut 1.0").kind,
        NodeKind::Immutable
    );
    // The side stack and working copy stay mutable.
    assert_eq!(
        node_by_description(&snapshot, "wip: side experiment").kind,
        NodeKind::Mutable
    );
    let active = snapshot.workstreams.iter().find(|ws| ws.is_active).unwrap();
    assert_eq!(active.node_ids, vec![snapshot.working_copy.clone()]);

    // The same expression gates mutations.
    let feature_id = node_by_description(&snapshot, "feat: first change").id.clone();
    let err = backend.describe(dir.path(), &feature_id, "nope").unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)));
    backend
        .describe(dir.path(), &snapshot.working_copy, "wip: still allowed")
        .unwrap();
}

#[test]
fn user_config_supplies_identity() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let config_dir = tempfile::tempdir().unwrap();
    let config_path = config_dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        "user.name = \"Config User\"\nuser.email = \"config@example.com\"\n\
         operation.username = \"config-user\"\noperation.hostname = \"config-host\"\n",
    )
    .unwrap();
    let backend =
        JjBackend::with_user_config(UserConfigSource::Paths(vec![config_path]));

    let snapshot = backend.open(dir.path()).unwrap();
    backend
        .describe(dir.path(), &snapshot.working_copy, "wip: signed work")
        .unwrap();

    // The operation records the configured identity...
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations[0].user, "config-user@config-host");

    // ...and the rewritten commit's committer comes from user config
    // (the original author is preserved by the rewrite).
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        dir.path(),
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let wc_commit_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    let commit = repo.store().get_commit(&wc_commit_id).unwrap();
    assert_eq!(commit.committer().name, "Config User");
    assert_eq!(commit.committer().email, "config@example.com");
    assert_eq!(commit.author().name, "Test User");
}

#[test]
fn conditional_user_config_applies_only_where_it_matches() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    build_test_repo(other.path());
    // A scope names the repo's folder canonically, as the CLI matches it
    // (a macOS tempdir is behind the /var symlink); a second file's own
    // `--when` names a folder that holds neither repo.
    let config_dir = tempfile::tempdir().unwrap();
    let config_path = config_dir.path().join("config.toml");
    let elsewhere_path = config_dir.path().join("elsewhere.toml");
    std::fs::write(
        &config_path,
        format!(
            "user.name = \"Config User\"\nuser.email = \"config@example.com\"\n\
             [[--scope]]\n--when.repositories = [{:?}]\nuser.email = \"scoped@example.com\"\n",
            crate::canonicalize_path(dir.path()).unwrap()
        ),
    )
    .unwrap();
    std::fs::write(
        &elsewhere_path,
        "--when.repositories = [\"/elsewhere\"]\nuser.email = \"elsewhere@example.com\"\n",
    )
    .unwrap();
    let backend =
        JjBackend::with_user_config(UserConfigSource::Paths(vec![config_path, elsewhere_path]));

    // The committer of the working copy a mutation rewrites.
    let committer_email = |root: &Path| {
        let snapshot = backend.open(root).unwrap();
        backend
            .describe(root, &snapshot.working_copy, "wip: work")
            .unwrap();
        let (_, repo) = backend.load_repo_at_head(root).unwrap();
        let wc_id = repo
            .view()
            .get_wc_commit_id(WorkspaceName::DEFAULT)
            .unwrap();
        let commit = repo.store().get_commit(wc_id).unwrap();
        commit.committer().email.clone()
    };
    assert_eq!(committer_email(dir.path()), "scoped@example.com");
    assert_eq!(committer_email(other.path()), "config@example.com");
}

#[test]
fn broken_immutable_heads_alias_is_a_hard_error() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    let wc_id = backend.open(dir.path()).unwrap().working_copy;

    write_repo_config(
        dir.path(),
        "[revset-aliases]\n'immutable_heads()' = 'bookmarks(exact:'\n",
    );
    let err = backend.open(dir.path()).unwrap_err();
    assert!(matches!(err, BackendError::ConfigInvalid(_)), "got {err:?}");

    // Mutations refuse too: gating safety on a fallback the user
    // overrode would let Jiji rewrite what jj considers immutable.
    let err = backend.describe(dir.path(), &wc_id, "text").unwrap_err();
    assert!(matches!(err, BackendError::ConfigInvalid(_)), "got {err:?}");
}

#[test]
fn refresh_records_working_copy_edits_then_converges() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();

    std::fs::write(dir.path().join("notes.txt"), "draft\n").unwrap();
    let snapshot = backend.refresh(dir.path()).unwrap();

    // The edit landed in `@` as the CLI's own snapshot operation...
    assert_eq!(snapshot.operations[0].description, "snapshot working copy");
    assert!(snapshot.operations[0].is_snapshot);
    let wc_node = snapshot
        .nodes
        .iter()
        .find(|n| n.id == snapshot.working_copy)
        .unwrap();
    assert!(!wc_node.is_empty);
    let detail = backend.change_detail(dir.path(), &snapshot.working_copy).unwrap();
    assert!(detail.files.iter().any(|f| f.path == "notes.txt"));

    // ...and an already-current repo records nothing and produces an
    // identical snapshot (what lets auto-refresh suppress republishing).
    let again = backend.refresh(dir.path()).unwrap();
    assert_eq!(again, snapshot);
}

/// Rewrites `@`'s tree out-of-band without updating the on-disk
/// working-copy state — what a mutation from another workspace's client
/// looks like to this one.
fn make_workspace_stale(root: &Path) {
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        root,
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let wc_id = repo
        .view()
        .get_wc_commit_id(WorkspaceName::DEFAULT)
        .unwrap()
        .clone();
    let wc_commit = repo.store().get_commit(&wc_id).unwrap();
    let tree = file_tree(repo.store(), &[("other.txt", "rewritten\n")]);
    let mut tx = repo.start_transaction();
    pollster::block_on(tx.repo_mut().rewrite_commit(&wc_commit).block_on().set_tree(tree).write())
        .unwrap();
    pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
    pollster::block_on(tx.commit("rewrite from elsewhere")).unwrap();
}

#[test]
fn refresh_degrades_to_read_only_when_workspace_is_stale() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    make_workspace_stale(dir.path());

    // Refresh still answers — read-only, without syncing — while
    // mutations keep refusing until the workspace is updated.
    let snapshot = backend.refresh(dir.path()).unwrap();
    assert_eq!(snapshot.operations[0].description, "rewrite from elsewhere");
    let err = backend
        .describe(dir.path(), &snapshot.working_copy, "nope")
        .unwrap_err();
    assert!(matches!(err, BackendError::StaleWorkspace(_)), "got {err:?}");
}

#[test]
fn stale_workspace_surfaces_in_snapshot_and_update_recovers_it() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();

    // A fresh repo reports a fresh current workspace and no stale item.
    let fresh = backend.open(dir.path()).unwrap();
    let current = fresh.workspaces.iter().find(|w| w.is_current).unwrap();
    assert!(current.is_default);
    assert!(!current.is_stale);
    assert!(fresh.conflicts.iter().all(|c| c.kind != ConflictKind::StaleWorkspace));

    check_out_working_copy(dir.path());
    make_workspace_stale(dir.path());

    // Detection: the summary flips and the inbox item names the current
    // workspace, pointing at the drawn working-copy row.
    let stale = backend.open(dir.path()).unwrap();
    assert!(stale.workspaces.iter().find(|w| w.is_current).unwrap().is_stale);
    let item = stale
        .conflicts
        .iter()
        .find(|c| c.kind == ConflictKind::StaleWorkspace)
        .unwrap();
    assert_eq!(item.workspace.as_deref(), Some("default"));
    assert_eq!(item.node_id.as_deref(), Some(stale.working_copy.as_str()));

    // An edit made while stale must survive the recovery.
    std::fs::write(dir.path().join("sneaky.txt"), "do not lose me\n").unwrap();

    let outcome = backend.update_stale_workspace(dir.path()).unwrap();
    assert_eq!(outcome.operation_id, None, "the checkout records no operation");
    assert!(
        outcome.summary.starts_with("Updated the workspace to"),
        "got {}",
        outcome.summary
    );

    // The repo's position is on disk now; the sneaky edit left the disk
    // (it is not part of the fresh tree) but was snapshotted into a
    // visible commit first, exactly like the CLI.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("other.txt")).unwrap(),
        "rewritten\n"
    );
    assert!(!dir.path().join("sneaky.txt").exists());
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        dir.path(),
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let sneaky = RepoPathBuf::from_internal_string("sneaky.txt").unwrap();
    let preserved = repo.view().heads().iter().any(|id| {
        let commit = repo.store().get_commit(id).unwrap();
        !pollster::block_on(commit.tree().path_value(&sneaky)).unwrap().is_absent()
    });
    assert!(preserved, "the stale working copy's edit was snapshotted");
    assert_workspace_fresh(dir.path());

    // The stale state cleared, and mutations work again. The rescued
    // stale copy is a visible sibling of the same change, so the change
    // is divergent and the outcome follows the checked-out copy by
    // commit id, the way a divergent copy is always addressed.
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(outcome.target_change.as_deref(), Some(after.working_copy.as_str()));
    assert!(!after.workspaces.iter().find(|w| w.is_current).unwrap().is_stale);
    assert!(after.conflicts.iter().all(|c| c.kind != ConflictKind::StaleWorkspace));
    backend.describe(dir.path(), &after.working_copy, "back to life").unwrap();

    // Running the recovery on a fresh workspace records nothing.
    let noop = backend.update_stale_workspace(dir.path()).unwrap();
    assert_eq!(noop.operation_id, None);
    assert_eq!(noop.summary, "The workspace is not stale");
}

#[test]
fn update_stale_workspace_recovers_when_the_working_copy_operation_is_lost() {
    let dir = tempfile::tempdir().unwrap();
    build_test_repo(dir.path());
    let backend = test_backend();
    check_out_working_copy(dir.path());
    make_workspace_stale(dir.path());

    // Simulate `jj op abandon` + `jj util gc` of the operation the
    // working copy was last updated at: reparent the op chain past it,
    // then delete its object.
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        dir.path(),
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let lost_id = workspace.working_copy().operation_id().clone();
    let lost_op = pollster::block_on(repo.loader().load_operation(&lost_id)).unwrap();
    let dest = pollster::block_on(lost_op.parents()).unwrap().remove(0);
    let head = repo.operation().clone();
    let stats = pollster::block_on(op_walk::reparent_range(
        repo.op_store().as_ref(),
        std::slice::from_ref(&lost_op),
        std::slice::from_ref(&head),
        &dest,
    ))
    .unwrap();
    pollster::block_on(
        repo.op_heads_store()
            .update_op_heads(&[head.id().clone()], &stats.new_head_ids[0]),
    )
    .unwrap();
    std::fs::remove_file(
        dir.path().join(".jj/repo/op_store/operations").join(lost_id.hex()),
    )
    .unwrap();
    drop(repo);
    drop(workspace);

    // Detection reports the lost-operation flavor...
    let snapshot = backend.open(dir.path()).unwrap();
    let item = snapshot
        .conflicts
        .iter()
        .find(|c| c.kind == ConflictKind::StaleWorkspace)
        .unwrap();
    assert!(item.summary.contains("no longer has"), "got {}", item.summary);

    // ...and recovery parks the workspace's files in a recovery commit,
    // which is a real, undoable operation.
    let outcome = backend.update_stale_workspace(dir.path()).unwrap();
    assert!(outcome.operation_id.is_some());
    assert!(
        outcome.summary.starts_with("Recovered the workspace"),
        "got {}",
        outcome.summary
    );

    let after = backend.open(dir.path()).unwrap();
    assert_eq!(outcome.target_change.as_deref(), Some(after.working_copy.as_str()));
    let wc_node = after.nodes.iter().find(|n| n.id == after.working_copy).unwrap();
    assert!(
        wc_node.description.starts_with("RECOVERY COMMIT"),
        "got {}",
        wc_node.description
    );
    assert!(after.conflicts.iter().all(|c| c.kind != ConflictKind::StaleWorkspace));
    assert_workspace_fresh(dir.path());
}

/// Without a revision a new workspace starts where `revsets.workspace-add`
/// resolves: here on the local `main`, which Jiji's `trunk()` falls back
/// to where jj's falls back to `root()`. With one it starts on that
/// change. Both operations are the open workspace's, as the CLI's are,
/// and the folder opens as the new workspace.
#[test]
fn add_workspace_starts_where_revsets_workspace_add_resolves() {
    let dir = tempfile::tempdir().unwrap();
    let base = crate::canonicalize_path(dir.path()).unwrap();
    let root = base.join("repo");
    std::fs::create_dir(&root).unwrap();
    build_test_repo(&root);
    let backend = test_backend();
    let before = backend.open(&root).unwrap();
    assert_eq!(before.workspaces[0].path.as_deref(), root.to_str());
    let id = |description| node_by_description(&before, description).id.clone();
    let (trunk, feature) = (id("release: cut 1.0"), id("feat: first change"));
    let parents_of = |name: &str| {
        let snapshot = backend.open(&root).unwrap();
        let added = snapshot.workspaces.iter().find(|w| w.name == name).unwrap();
        let wc = added.working_copy_node.as_deref().unwrap();
        let node = snapshot.nodes.iter().find(|n| n.id == wc).unwrap();
        node.parents.clone()
    };

    let agent = base.join("repo-agent");
    backend.add_workspace(&root, "agent", &agent, None).unwrap();
    let after = backend.open(&root).unwrap();
    let added = after.workspaces.iter().find(|w| w.name == "agent").unwrap();
    assert_eq!(added.path.as_deref(), agent.to_str());
    assert_eq!(parents_of("agent"), [trunk]);
    let created = "create initial working-copy commit in workspace agent";
    assert_eq!(after.operations[0].description, created);
    assert_eq!(after.operations[1].description, "add workspace 'agent'");
    let (_, repo) = backend.load_repo_at_head(&root).unwrap();
    let earlier = pollster::block_on(repo.operation().parents()).unwrap();
    for op in [repo.operation(), &earlier[0]] {
        assert_eq!(op.metadata().workspace_name.as_deref(), Some(DEFAULT));
    }
    let opened = backend.open(&agent).unwrap().workspaces;
    assert!(opened.iter().any(|w| w.name == "agent" && w.is_current));
    assert_workspace_fresh(&agent);

    let review = base.join("repo-review");
    backend
        .add_workspace(&root, "review", &review, Some(&feature))
        .unwrap();
    assert_eq!(parents_of("review"), [feature]);
}

/// jj's refusals, each before anything is made or recorded.
#[test]
fn add_workspace_refuses_a_taken_name_a_full_folder_and_no_name() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("repo");
    std::fs::create_dir(&root).unwrap();
    build_test_repo(&root);
    let backend = test_backend();
    let (unmade, full) = (dir.path().join("unmade"), dir.path().join("full"));
    std::fs::create_dir(&full).unwrap();
    std::fs::write(full.join("notes.txt"), "mine\n").unwrap();
    let refusal = |name: &str, folder: &Path| {
        let refused = backend.add_workspace(&root, name, folder, None);
        refused.unwrap_err().to_string()
    };

    assert!(refusal("default", &unmade).contains("already a workspace"));
    assert!(refusal("full", &full).contains("not an empty folder"));
    assert!(refusal("", &unmade).contains("needs a name"));
    assert!(!unmade.exists());
    assert_eq!(std::fs::read_dir(&full).unwrap().count(), 1);
    let after = backend.open(&root).unwrap();
    assert_eq!(after.operations[0].description, "set up test stack");
    assert_eq!(after.workspaces.len(), 1);
}

fn colocated_pair(dir: &Path) -> (JjBackend, PathBuf, PathBuf) {
    let base = crate::canonicalize_path(dir).unwrap();
    let root = base.join("repo");
    std::fs::create_dir(&root).unwrap();
    let backend = test_backend();
    build_colocated_repo(&root, &backend);
    let agent = base.join("repo-agent");
    backend.add_workspace(&root, "agent", &agent, None).unwrap();
    (backend, root, agent)
}

#[test]
fn colocated_recovery_does_not_require_a_deleted_folder() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, root, agent) = colocated_pair(dir.path());
    let added = backend.open(&root).unwrap().operations[0].id.clone();
    backend.forget_workspace(&root, "agent").unwrap();
    std::fs::remove_dir_all(&agent).unwrap();
    backend.undo(&root).unwrap();
    backend.redo(&root).unwrap();
    backend.restore_operation(&root, &added).unwrap();
    assert!(!agent.exists());
    assert!(backend
        .open(&root)
        .unwrap()
        .workspaces
        .iter()
        .any(|w| w.name == "agent"));
}

#[test]
fn colocated_recovery_preserves_the_primary_checkout() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, root, agent) = colocated_pair(dir.path());
    let added = backend.open(&agent).unwrap().operations[0].id.clone();
    backend.forget_workspace(&agent, "default").unwrap();
    std::fs::write(root.join("file.txt"), "keep this\n").unwrap();
    git(&root, &["add", "file.txt"]);
    backend.undo(&agent).unwrap();
    backend.redo(&agent).unwrap();
    backend.restore_operation(&agent, &added).unwrap();
    assert!(root.join(".git").is_dir());
    assert_eq!(git(&root, &["show", ":file.txt"]), "keep this");
    assert_eq!(
        std::fs::read_to_string(root.join("file.txt")).unwrap(),
        "keep this\n"
    );
}

#[test]
fn colocated_recovery_keeps_a_committed_link_if_checkout_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, root, agent) = colocated_pair(dir.path());
    let added = backend.open(&root).unwrap().operations[0].id.clone();
    backend.forget_workspace(&root, "agent").unwrap();
    std::fs::write(root.join("file.txt"), "a different tree\n").unwrap();
    let (_guard, mut workspace, repo) = backend.begin_mutation(&root, None).unwrap();
    let target = resolve_operation(&repo, &added)
        .unwrap()
        .view()
        .block_on()
        .unwrap();
    let mut tx = repo.start_transaction();
    tx.repo_mut().set_view(view_with_git_state_kept(
        target.store_view(),
        repo.view().store_view(),
    ));
    // A long filename fits in a Git tree but cannot be materialized on
    // disk. Fail during checkout, after committing the workspace link.
    let id = tx.repo().view().get_wc_commit_id(DEFAULT).unwrap();
    let wc = repo.store().get_commit(id).unwrap();
    let tree = file_tree(repo.store(), &[(&"x".repeat(4096), "too long")]);
    tx.repo_mut()
        .rewrite_commit(&wc)
        .block_on()
        .set_tree(tree)
        .write()
        .block_on()
        .unwrap();
    let result =
        finish_workspace_change(&mut workspace, &repo, tx, "restore".into(), Some(&target));
    assert!(result.is_err());
    let head = load_head(&workspace).unwrap();
    assert!(head
        .view()
        .git_head(WorkspaceName::new("agent"))
        .is_present());
    assert!(agent.join(".git").is_file());
}

/// In a colocated repository the new workspace is a Git worktree on the
/// commit it starts from, with jj's folder ignored. Forgetting it takes
/// it off the list and unlinks the worktree, and its files stay.
#[test]
fn colocated_add_makes_a_git_worktree_and_forget_unlinks_it() {
    let dir = tempfile::tempdir().unwrap();
    let (backend, root, agent) = colocated_pair(dir.path());
    // Compare paths, since Git for Windows prints forward slashes.
    let listed = || {
        git(&root, &["worktree", "list", "--porcelain", "-z"])
            .split('\0')
            .filter_map(|field| field.strip_prefix("worktree "))
            .any(|path| Path::new(path) == agent)
    };
    let file = || std::fs::read_to_string(agent.join("file.txt")).unwrap();

    assert!(listed());
    let main = git(&root, &["rev-parse", "main"]);
    assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
    assert_eq!(git(&agent, &["status", "--porcelain"]), "");
    assert_eq!(file(), "one\n");

    let outcome = backend.forget_workspace(&root, "agent").unwrap();
    assert_eq!(outcome.summary, "Forgot workspace agent");
    let after = backend.open(&root).unwrap();
    assert_eq!(after.operations[0].description, "forget workspace agent");
    assert!(after.workspaces.iter().all(|w| w.name != "agent"));
    assert!(!listed());
    assert!(!agent.join(".git").exists());
    assert_eq!(file(), "one\n");

    std::fs::write(agent.join("file.txt"), "local edits\n").unwrap();
    backend.undo(&root).unwrap();
    assert!(listed());
    assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
    assert!(git(&agent, &["status", "--porcelain"]).contains("file.txt"));
    assert_eq!(file(), "local edits\n");
    backend.redo(&root).unwrap();
    assert!(!listed());
    assert!(!agent.join(".git").exists());
    assert_eq!(file(), "local edits\n");
    backend.revert_operation(&root, &outcome.operation_id.unwrap()).unwrap();
    assert!(listed());
    assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
    assert_eq!(file(), "local edits\n");

    let added = backend.open(&root).unwrap().operations[0].id.clone();
    backend.forget_workspace(&root, "agent").unwrap();
    std::fs::write(agent.join(".git"), "unrelated").unwrap();
    assert!(backend.undo(&root).is_err());
    assert_eq!(std::fs::read_to_string(agent.join(".git")).unwrap(), "unrelated");
    assert!(backend.open(&root).unwrap().workspaces.iter().all(|w| w.name != "agent"));
    std::fs::remove_file(agent.join(".git")).unwrap();
    backend.restore_operation(&root, &added).unwrap();
    assert_eq!(git(&agent, &["rev-parse", "HEAD"]), main);
    assert_eq!(file(), "local edits\n");
}

#[test]
fn init_colocated_takes_over_a_plain_git_repo() {
    let dir = tempfile::tempdir().unwrap();
    let root = crate::canonicalize_path(dir.path()).unwrap();
    let backend = test_backend();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["config", "user.name", "Git User"]);
    git(&root, &["config", "user.email", "git@example.com"]);
    std::fs::write(root.join("readme.md"), "hello\n").unwrap();
    git(&root, &["add", "readme.md"]);
    git(&root, &["commit", "-q", "-m", "Initial commit"]);
    let head = git(&root, &["rev-parse", "HEAD"]);
    std::fs::create_dir(root.join("src")).unwrap();

    // Opening the repo, or a folder inside it, names the Git root.
    let err = backend.open(&root.join("src")).unwrap_err();
    match err {
        BackendError::GitRepoWithoutJj(git_root) => {
            assert_eq!(Path::new(&git_root), root.as_path())
        }
        other => panic!("expected GitRepoWithoutJj, got {other:?}"),
    }

    backend.init_colocated(&root).unwrap();
    assert_eq!(
        std::fs::read_to_string(root.join(".jj/.gitignore")).unwrap(),
        "/*\n"
    );
    // Git ignores jj's folder and still sees a clean checkout.
    assert_eq!(git(&root, &["status", "--porcelain"]), "");

    let snapshot = backend.refresh(&root).unwrap();
    let wc = snapshot
        .nodes
        .iter()
        .find(|n| n.id == snapshot.working_copy)
        .unwrap();
    assert!(wc.is_empty);
    let parent = snapshot
        .nodes
        .iter()
        .find(|n| wc.parents.contains(&n.id))
        .expect("the working copy sits on git HEAD");
    assert!(head.starts_with(&parent.commit_id), "{} vs {head}", parent.commit_id);
    assert_eq!(parent.description, "Initial commit");
    assert!(parent.bookmarks.iter().any(|b| b == "main"));

    let again = backend.init_colocated(&root).unwrap_err();
    assert!(again.to_string().contains("already has a .jj folder"));
}

#[test]
fn init_colocated_refuses_folders_that_are_not_git_roots() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let err = backend.init_colocated(dir.path()).unwrap_err();
    assert!(err.to_string().contains("not the root of a Git repository"));
    assert!(!dir.path().join(".jj").exists());
}

/// Runs git against the colocated repo, like a user in a terminal.
fn git(root: &Path, args: &[&str]) -> String {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .expect("git binary available");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A colocated repo built through real backend mutations (so git HEAD
/// and refs are exported the way the app leaves them): `main` bookmark
/// on a described "first change", with an empty working copy on top.
/// Returns the first change's snapshot node id.
fn build_colocated_repo(root: &Path, backend: &JjBackend) -> String {
    let settings = test_settings();
    let hash = gix::hash::Kind::Sha1;
    pollster::block_on(Workspace::init_colocated_git(
        &settings, root, DEFAULT, hash,
    ))
    .unwrap();
    // The backend loads its own settings (`UserConfigSource::None`), so
    // author identity has to come from repo config — like any real repo
    // has. Push refuses authorless commits, exactly like the CLI.
    write_repo_config(
        root,
        "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n",
    );
    std::fs::write(root.join("file.txt"), "one\n").unwrap();
    backend.refresh(root).unwrap();
    let first = backend.refresh(root).unwrap().working_copy;
    backend.describe(root, &first, "first change").unwrap();
    backend.create_bookmark(root, "main", &first).unwrap();
    backend.new_change(root, &first).unwrap();
    first
}

/// Jiji's writers to one repo take turns. A refresh (the watcher's)
/// that starts while another writer holds the repo — here the test,
/// standing in for a fetch that has moved git refs but not committed
/// its operation yet — waits, then loads the head that writer
/// committed. Racing instead, it would import the half-fetched refs as
/// a sibling operation, and jj's reconcile of the two could rebase
/// trunk.
#[test]
fn writers_to_one_repo_take_turns() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    let first_commit = {
        let snapshot = backend.open(dir.path()).unwrap();
        let short = &snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id;
        git(dir.path(), &["rev-parse", short])
    };

    let (write, workspace, repo) = backend.load_repo_for_write(dir.path()).unwrap();
    git(dir.path(), &["branch", "topic", &first_commit]);
    // Its own backend instance: the lock is process-wide.
    let refresher = std::thread::spawn({
        let path = dir.path().to_owned();
        move || test_backend().refresh(&path).unwrap()
    });
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(!refresher.is_finished(), "the refresh waits for the writer");

    let mut tx = repo.start_transaction();
    let options = git_import_options(workspace.settings()).unwrap();
    pollster::block_on(git::import_refs(tx.repo_mut(), &options)).unwrap();
    pollster::block_on(tx.commit("fetch from git remote(s) origin")).unwrap();
    drop(write);

    let snapshot = refresher.join().unwrap();
    assert_eq!(
        snapshot.operations[0].description, "fetch from git remote(s) origin",
        "the refresh found the refs already imported and recorded nothing"
    );
    assert!(snapshot.bookmarks.iter().any(|b| b.name == "topic"));
}

#[test]
fn refresh_imports_externally_moved_git_refs() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    let before = backend.open(dir.path()).unwrap();
    let first_commit = before
        .nodes
        .iter()
        .find(|n| n.id == first)
        .unwrap()
        .commit_id
        .clone();

    // A branch created by plain git appears as a bookmark on refresh.
    git(dir.path(), &["branch", "topic", &first_commit]);
    let snapshot = backend.refresh(dir.path()).unwrap();

    assert_eq!(snapshot.operations[0].description, "import git refs");
    let topic = snapshot
        .bookmarks
        .iter()
        .find(|b| b.name == "topic")
        .expect("externally-created branch imported");
    assert_eq!(topic.target, first);
    assert!(topic.is_local);
}

#[test]
fn refresh_imports_externally_moved_git_head() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);

    // Stack a second described change so HEAD has somewhere to move
    // back from (git HEAD tracks the working copy's parent).
    std::fs::write(dir.path().join("two.txt"), "two\n").unwrap();
    let second = backend.refresh(dir.path()).unwrap().working_copy;
    backend.describe(dir.path(), &second, "second change").unwrap();
    backend.new_change(dir.path(), &second).unwrap();

    let before = backend.open(dir.path()).unwrap();
    let first_commit = before
        .nodes
        .iter()
        .find(|n| n.id == first)
        .unwrap()
        .commit_id
        .clone();

    // `git checkout` in a terminal moves HEAD and the on-disk files;
    // refresh imports it as a fresh working copy on the new HEAD.
    git(dir.path(), &["checkout", "--detach", &first_commit]);
    let snapshot = backend.refresh(dir.path()).unwrap();

    assert!(snapshot
        .operations
        .iter()
        .any(|op| op.description == "import git head"));
    let wc_node = snapshot
        .nodes
        .iter()
        .find(|n| n.id == snapshot.working_copy)
        .unwrap();
    assert_eq!(wc_node.parents, vec![first.clone()]);
    assert!(wc_node.is_empty);
    // git updated the files; nothing bogus was snapshotted into `@`.
    assert!(!dir.path().join("two.txt").exists());

    // The discardable old working copy was abandoned, not left behind
    // as a stray sibling of the second change.
    let second_node = snapshot.nodes.iter().find(|n| n.id == second).unwrap();
    let children: Vec<_> = snapshot
        .nodes
        .iter()
        .filter(|n| n.parents.contains(&second_node.id))
        .collect();
    assert!(children.is_empty(), "old empty wc abandoned: {children:?}");
}

#[test]
fn mutations_import_externally_moved_git_refs_first() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    let before = backend.open(dir.path()).unwrap();
    let first_commit = before
        .nodes
        .iter()
        .find(|n| n.id == first)
        .unwrap()
        .commit_id
        .clone();

    git(dir.path(), &["branch", "topic", &first_commit]);
    backend
        .describe(dir.path(), &before.working_copy, "wip: described")
        .unwrap();

    // The import ran as its own operation before the describe, exactly
    // like the CLI does at the start of every command.
    let snapshot = backend.open(dir.path()).unwrap();
    assert!(snapshot.operations[0].description.starts_with("describe commit"));
    assert_eq!(snapshot.operations[1].description, "import git refs");
    assert!(snapshot.bookmarks.iter().any(|b| b.name == "topic"));
}

/// A bare git repo in its own directory, wired into the colocated
/// fixture as the `origin` remote — pushes run against it over the
/// file transport, no network or auth involved.
fn add_bare_origin(root: &Path, bare: &Path) {
    add_bare_remote(root, bare, "origin");
}

/// Same, under any remote name — how the fetch tests build multi-remote
/// shapes.
fn add_bare_remote(root: &Path, bare: &Path, name: &str) {
    git(bare, &["init", "--bare", "--quiet"]);
    git(root, &["remote", "add", name, bare.to_str().unwrap()]);
}

/// Writes a new commit (empty tree) directly into a bare repo and
/// points `branch` at it — how tests move a remote out-of-band without
/// a second clone. Returns the full commit hex.
fn bare_commit(bare: &Path, branch: &str, parent: &str, message: &str) -> String {
    let tree = git(bare, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
    let commit = git(
        bare,
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            message,
        ],
    );
    git(bare, &["update-ref", &format!("refs/heads/{branch}"), &commit]);
    commit
}

/// Full commit hex a bare repo's branch points at, `None` when the
/// branch does not exist.
fn bare_branch(bare: &Path, name: &str) -> Option<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(bare)
        .args(["rev-parse", "--verify", "--quiet", &format!("refs/heads/{name}")])
        .output()
        .expect("git binary available");
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).unwrap().trim().to_owned())
}

#[test]
fn ssh_aliases_use_the_first_literal_hostname() {
    let config = "Host other\n HostName git.example\nHost work github-work\n HostName = github.com # account\nHost *\n HostName other";
    assert_eq!(ssh_hostname(config, "GITHUB-work"), Some("github.com"));
    assert_eq!(ssh_hostname(config, "other"), Some("git.example"));
    for rule in [
        "Include file",
        "Match exec cmd",
        "Host github-*",
        "HostName %h",
    ] {
        assert_eq!(
            ssh_hostname(&format!("{rule}\n{config}"), "github-work"),
            None
        );
    }
}

#[test]
fn snapshots_distinguish_push_destinations_from_fetch_urls() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    build_colocated_repo(root, &backend);
    let add = |key: &str, url: &str| git(root, &["config", "--add", key, url]);
    let remote = || backend.open(root).unwrap().git_remotes.remove(0);
    let url = "https://github.com/o/r.git";
    add("remote.origin.url", url);
    assert_eq!(remote(), GitRemote::new("origin", url));
    add(
        "url.git@github.com:me/.pushInsteadOf",
        "https://github.com/o/",
    );
    assert_eq!(
        remote().push_url.as_deref(),
        Some("git@github.com:me/r.git")
    );
    add("remote.origin.pushurl", "git@github.com:o/r.git");
    assert_eq!(remote().push_url.as_deref(), Some("git@github.com:o/r.git"));
    add("remote.origin.pushurl", "git@github.com:them/r.git");
    assert_eq!(remote().push_url, None);
    add(
        "url.git@github.com:team/.insteadOf",
        "https://github.com/o/",
    );
    assert_eq!(remote().url, git(root, &["remote", "get-url", "origin"]));
    add("remote.origin.url", "git@github.com:another/r.git");
    assert_eq!(remote().url, "git@github.com:team/r.git");
    add(
        "remote.secure.url",
        "https://example:secret@github.com/me/repo",
    );
    let secure = backend.open(root).unwrap().git_remotes.remove(1);
    assert_eq!(
        secure,
        GitRemote::new("secure", "https://github.com/me/repo")
    );
    add("remote.ssh.url", "ssh://git:secret@github.com/me/r.git");
    assert_eq!(
        backend.open(root).unwrap().git_remotes.remove(2),
        GitRemote::new("ssh", "ssh://git@github.com/me/r.git")
    );
}

#[test]
fn a_push_only_remote_accepts_an_explicit_push() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    let url = bare.path().to_str().unwrap();
    git(root, &["config", "remote.origin.pushurl", url]);
    git(root, &["config", "--unset", "remote.origin.url"]);
    backend
        .push_bookmarks(root, &["main".into()], Some("origin"))
        .unwrap();
    assert_eq!(
        bare_branch(bare.path(), "main").unwrap(),
        git(root, &["rev-parse", "main"])
    );
}

#[test]
fn publish_checks_for_new_edits_after_creating_the_bookmark_and_before_pushing() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    let before = backend.refresh(root).unwrap();
    let created = backend
        .create_publish_bookmarks(
            root,
            &[("review".into(), first)],
            Some(&before.operations[0].id),
        )
        .unwrap();
    std::fs::write(root.join("file.txt"), "new edit\n").unwrap();
    let push = |operation: &str| {
        backend.push_checked(
            root,
            &["review".into()],
            Some("origin"),
            Some((&before.git_remotes[0], Some(operation))),
        )
    };
    assert!(matches!(
        push(created.operation_id.as_deref().unwrap()),
        Err(BackendError::StalePreview)
    ));
    assert!(bare_branch(bare.path(), "review").is_none());
    let refreshed = backend.open(root).unwrap();
    assert!(refreshed.bookmarks.iter().any(|b| b.name == "review"));
    push(&refreshed.operations[0].id).unwrap();
    assert!(bare_branch(bare.path(), "review").is_some());
}

#[test]
fn push_creates_moves_and_deletes_remote_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let _first = build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());
    // `git.push` may be a list since jj 0.46.
    let identity = "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n";
    write_repo_config(dir.path(), &format!("{identity}git.push = [\"origin\"]\n"));

    // Pushing a new bookmark creates the remote branch and starts
    // tracking it; an immutable target (main is trunk) is fine — a
    // push rewrites nothing.
    let outcome = backend
        .push_bookmarks(dir.path(), &["main".into()], None)
        .unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, "Pushed main to origin");
    assert!(outcome.target_change.is_none());
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "push bookmark main to git remote origin"
    );
    let main = snapshot.bookmarks.iter().find(|b| b.name == "main").unwrap();
    assert_eq!(main.remote.as_deref(), Some("origin"));
    assert_eq!(main.sync, SyncState::Synced);
    let first_commit = node_by_description(&snapshot, "first change").commit_id.clone();
    assert!(bare_branch(bare.path(), "main").unwrap().starts_with(&first_commit));

    // Everything in place records nothing, like the CLI's "Nothing
    // changed."; requested names already matching are just skipped.
    let noop = backend
        .push_bookmarks(dir.path(), &["main".into()], None)
        .unwrap();
    assert!(noop.operation_id.is_none());
    assert_eq!(noop.summary, "Everything is already pushed to origin");

    // Stack two described bookmarks on top; a mixed request pushes
    // only what moved and the op description names exactly that.
    let feature_change = backend.open(dir.path()).unwrap().working_copy;
    backend.describe(dir.path(), &feature_change, "feat: work").unwrap();
    backend.create_bookmark(dir.path(), "feature", &feature_change).unwrap();
    backend.new_change(dir.path(), &feature_change).unwrap();
    let stacked_change = backend.open(dir.path()).unwrap().working_copy;
    backend.describe(dir.path(), &stacked_change, "feat: stacked").unwrap();
    backend.create_bookmark(dir.path(), "stacked", &stacked_change).unwrap();
    backend.new_change(dir.path(), &stacked_change).unwrap();
    let outcome = backend
        .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
        .unwrap();
    assert_eq!(outcome.summary, "Pushed feature to origin");
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "push bookmark feature to git remote origin"
    );

    // Rewriting the stack moves both bookmarks; one call pushes both
    // in one operation, with the CLI's plural op description.
    backend
        .describe(dir.path(), &feature_change, "feat: work, amended")
        .unwrap();
    let outcome = backend
        .push_bookmarks(dir.path(), &["feature".into(), "stacked".into()], None)
        .unwrap();
    assert_eq!(outcome.summary, "Pushed 2 bookmarks to origin");
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "push bookmarks feature, stacked to git remote origin"
    );
    for name in ["feature", "stacked"] {
        let bookmark = snapshot.bookmarks.iter().find(|b| b.name == name).unwrap();
        assert_eq!(bookmark.sync, SyncState::Synced, "{name} synced after push");
        let target_commit = snapshot
            .nodes
            .iter()
            .find(|n| n.id == bookmark.target)
            .unwrap()
            .commit_id
            .clone();
        assert!(
            bare_branch(bare.path(), name).unwrap().starts_with(&target_commit),
            "{name} on the remote where jj says it is"
        );
    }

    // Deleting locally and pushing the name propagates the deletion:
    // the remote branch goes away and the tombstone with it.
    backend.delete_bookmark(dir.path(), "stacked").unwrap();
    let outcome = backend
        .push_bookmarks(dir.path(), &["stacked".into()], None)
        .unwrap();
    assert_eq!(outcome.summary, "Deleted stacked on origin");
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "push bookmark stacked to git remote origin"
    );
    assert!(bare_branch(bare.path(), "stacked").is_none());
    assert!(!snapshot.bookmarks.iter().any(|b| b.name == "stacked"));
}

#[test]
fn push_checks_private_ancestors_before_sending_any_bookmark() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    let tip = backend.open(root).unwrap().working_copy;
    backend.describe(root, &tip, "public").unwrap();
    backend.create_bookmark(root, "topic", &tip).unwrap();
    let push = || backend.push_bookmarks(root, &["topic".into()], None);
    for config in ["git.private-commits = 'unknown_function()'", "git.private-commits = true"] {
        write_repo_config(root, config);
        assert!(matches!(push(), Err(BackendError::ConfigInvalid(_))));
    }
    write_repo_config(root, "git.private-commits = 'secret()'\n[revset-aliases]\n'secret()' = 'main'");
    let err = push().unwrap_err();
    assert!(err.to_string().contains("it is private"), "{err}");
    assert!(bare_branch(bare.path(), "topic").is_none());
    // Once the ancestor is on this remote it is no longer outgoing.
    write_repo_config(root, "");
    backend.push_bookmarks(root, &["main".into()], None).unwrap();
    write_repo_config(root, "git.private-commits = 'main'");
    push().unwrap();
    assert!(bare_branch(bare.path(), "topic").is_some());
}

#[test]
fn push_refuses_unpresentable_commits_and_bad_requests() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());
    let before = backend.open(dir.path()).unwrap();
    let first_commit = node_by_description(&before, "first change").commit_id.clone();

    // A bookmark on the undescribed working copy refuses with the
    // CLI's wording, recording nothing.
    let wc = before.working_copy.clone();
    backend.create_bookmark(dir.path(), "wip", &wc).unwrap();
    let top_op = backend.open(dir.path()).unwrap().operations[0].id.clone();
    let err = backend
        .push_bookmarks(dir.path(), &["wip".into()], None)
        .unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
    assert!(err.to_string().contains("has no description"), "{err}");
    assert!(bare_branch(bare.path(), "wip").is_none());

    // A conflicted commit refuses the same way.
    backend.describe(dir.path(), &wc, "feat: ours").unwrap();
    std::fs::write(dir.path().join("notes.txt"), "ours\n").unwrap();
    backend.refresh(dir.path()).unwrap();
    backend.new_change(dir.path(), &first).unwrap();
    let theirs = backend.open(dir.path()).unwrap().working_copy;
    std::fs::write(dir.path().join("notes.txt"), "theirs\n").unwrap();
    backend.describe(dir.path(), &theirs, "feat: theirs").unwrap();
    backend.move_change(dir.path(), &theirs, &wc).unwrap();
    backend.create_bookmark(dir.path(), "cbm", &theirs).unwrap();
    let err = backend
        .push_bookmarks(dir.path(), &["cbm".into()], None)
        .unwrap_err();
    assert!(err.to_string().contains("has conflicts"), "{err}");

    // Unknown names refuse (the CLI warns and exits cleanly — from an
    // explicit UI action that is a stale plan); unknown remotes and
    // empty requests refuse too.
    let err = backend
        .push_bookmarks(dir.path(), &["nope".into()], None)
        .unwrap_err();
    assert!(matches!(err, BackendError::BookmarkMissing(_)), "got {err:?}");
    let err = backend
        .push_bookmarks(dir.path(), &["wip".into()], Some("upstream"))
        .unwrap_err();
    assert!(err.to_string().contains("no git remote named"), "{err}");
    let err = backend.push_bookmarks(dir.path(), &[], None).unwrap_err();
    assert!(err.to_string().contains("no bookmarks"), "{err}");

    // A remote branch jj never tracked blocks a same-name local push,
    // like the CLI's "Non-tracking remote bookmark exists". Plain git
    // creates it (and the local remote-tracking ref); the refresh
    // imports it untracked.
    let full_first = git(dir.path(), &["rev-parse", &first_commit]);
    git(
        dir.path(),
        &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/standalone")],
    );
    backend.refresh(dir.path()).unwrap();
    backend.create_bookmark(dir.path(), "standalone", &first).unwrap();
    let err = backend
        .push_bookmarks(dir.path(), &["standalone".into()], None)
        .unwrap_err();
    assert!(err.to_string().contains("non-tracking remote bookmark"), "{err}");

    // A conflicted bookmark refuses before anything runs. The two
    // concurrent moves need *sibling* targets — ancestor/descendant
    // adds fast-forward instead of conflicting.
    backend.new_change(dir.path(), &first).unwrap();
    let sibling = backend.open(dir.path()).unwrap().working_copy;
    let settings = test_settings();
    let workspace = load_workspace(
        &settings,
        dir.path(),
        &default_backend_factories(),
        &default_working_copy_factories(),
    )
    .unwrap();
    let repo = pollster::block_on(workspace.load_at_head()).unwrap();
    let ours_commit = resolve_change_commit(&repo, &wc).unwrap();
    let sibling_commit = resolve_change_commit(&repo, &sibling).unwrap();
    for (commit, op) in [(&ours_commit, "release at ours"), (&sibling_commit, "release at sibling")] {
        let mut tx = repo.start_transaction();
        tx.repo_mut().set_local_bookmark_target(
            RefName::new("release"),
            RefTarget::normal(commit.id().clone()),
        );
        pollster::block_on(tx.commit(op)).unwrap();
    }
    let err = backend
        .push_bookmarks(dir.path(), &["release".into()], None)
        .unwrap_err();
    assert!(err.to_string().contains("is conflicted"), "{err}");

    // None of the refusals recorded a push operation.
    let ops = backend.open(dir.path()).unwrap().operations;
    assert!(
        ops.iter().all(|op| !op.description.starts_with("push bookmark")),
        "refusals recorded nothing"
    );
    let _ = top_op;
}

#[test]
fn push_refuses_when_the_remote_moved_underneath() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());
    let feature_change = backend.open(dir.path()).unwrap().working_copy;
    backend.describe(dir.path(), &feature_change, "feat: work").unwrap();
    backend
        .create_bookmark(dir.path(), "feature", &feature_change)
        .unwrap();
    backend
        .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
        .unwrap();

    // Someone else moves the remote branch (straight in the bare repo,
    // so this workspace has no idea). The next push must not overwrite
    // their move: the force-with-lease expectation fails and nothing
    // records — the CLI's exact posture.
    let first_snapshot = backend.open(dir.path()).unwrap();
    let first_commit_full = bare_branch(bare.path(), "main").unwrap();
    git(bare.path(), &["update-ref", "refs/heads/feature", &first_commit_full]);
    backend
        .describe(dir.path(), &feature_change, "feat: work, amended")
        .unwrap();
    let err = backend
        .push_bookmarks(dir.path(), &["feature".into()], None)
        .unwrap_err();
    assert!(matches!(err, BackendError::MutationFailed(_)), "got {err:?}");
    assert!(err.to_string().contains("moved on the remote"), "{err}");
    assert!(err.to_string().contains("fetch"), "{err}");
    let ops = backend.open(dir.path()).unwrap().operations;
    assert!(
        ops[0].description.starts_with("describe commit"),
        "the failed push recorded nothing: {}",
        ops[0].description
    );
    // The remote still holds the other client's position.
    assert_eq!(bare_branch(bare.path(), "feature").unwrap(), first_commit_full);
    let _ = (first, first_snapshot);
}
#[test]
fn fetch_imports_remote_moves_and_prunes() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());

    // Local work published: `feature` on the described change under the
    // working copy, `main` as trunk, both tracked after the push.
    let feature_change = backend.open(dir.path()).unwrap().working_copy;
    backend
        .describe(dir.path(), &feature_change, "feat: local work")
        .unwrap();
    backend
        .create_bookmark(dir.path(), "feature", &feature_change)
        .unwrap();
    backend.new_change(dir.path(), &feature_change).unwrap();
    backend
        .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
        .unwrap();

    // Nothing new on the remote: records nothing, like the CLI's
    // "Nothing changed.".
    let noop = backend.git_fetch(dir.path(), None).unwrap();
    assert!(noop.operation_id.is_none());
    assert_eq!(noop.summary, "Nothing new on origin");

    // Someone lands a commit on the remote's main (straight in the
    // bare repo, so this workspace has no idea). A dirty on-disk edit
    // snapshots first, like every mutation. Fetch imports the move:
    // the tracked local main fast-forwards, and the feature stack now
    // reads behind trunk — "the remote moved under you" made visible.
    std::fs::write(dir.path().join("dirty.txt"), "dirty\n").unwrap();
    let old_main = bare_branch(bare.path(), "main").unwrap();
    let new_main = bare_commit(bare.path(), "main", &old_main, "upstream: lands work");
    let before = backend.open(dir.path()).unwrap();
    let checks = backend.check_remotes(dir.path(), None).unwrap();
    assert_eq!(checks.len(), 1);
    assert_eq!(checks[0].moved, ["main"]);
    assert_eq!(checks[0].changes(), 1);
    assert_eq!(
        backend.open(dir.path()).unwrap(),
        before,
        "checking must not snapshot dirty edits or update remote bookmarks"
    );
    let outcome = backend.git_fetch(dir.path(), None).unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, "Fetched 1 bookmark update from origin");
    assert!(outcome.target_change.is_none());
    assert_eq!(
        backend.check_remotes(dir.path(), None).unwrap()[0].changes(),
        0
    );
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "fetch from git remote(s) origin"
    );
    assert_eq!(snapshot.operations[1].description, "snapshot working copy");
    let main = snapshot.bookmarks.iter().find(|b| b.name == "main").unwrap();
    assert_eq!(main.sync, SyncState::Synced, "tracked main followed the remote");
    let main_node = snapshot.nodes.iter().find(|n| n.id == main.target).unwrap();
    assert!(new_main.starts_with(&main_node.commit_id));
    let feature_stream = snapshot
        .workstreams
        .iter()
        .find(|w| w.bookmark.as_deref() == Some("feature"))
        .expect("feature stack still a workstream");
    assert_eq!(feature_stream.behind_trunk, 1, "stack reads behind the moved trunk");

    // Deleting a branch on the remote prunes on fetch: the tracked
    // local bookmark follows the deletion, the now-unreachable commit
    // is abandoned (`git.abandon-unreachable-commits`), and its
    // descendant working copy rebases onto the surviving parent.
    git(bare.path(), &["update-ref", "-d", "refs/heads/feature"]);
    git(
        bare.path(),
        &["update-ref", "refs/heads/new-branch", &new_main],
    );
    let checks = backend
        .check_remotes(dir.path(), Some(&["origin".to_owned()]))
        .unwrap();
    assert_eq!(checks[0].added, ["new-branch"]);
    assert_eq!(checks[0].removed, ["feature"]);
    git(bare.path(), &["update-ref", "-d", "refs/heads/new-branch"]);
    let outcome = backend.git_fetch(dir.path(), None).unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, "Fetched 1 bookmark update from origin");
    let snapshot = backend.open(dir.path()).unwrap();
    assert!(
        !snapshot.bookmarks.iter().any(|b| b.name == "feature"),
        "tracked bookmark followed the remote deletion"
    );
    assert!(
        !snapshot
            .nodes
            .iter()
            .any(|n| n.description.starts_with("feat: local work")),
        "unreachable commit abandoned"
    );
    let wc_node = snapshot
        .nodes
        .iter()
        .find(|n| n.id == snapshot.working_copy)
        .unwrap();
    assert_eq!(wc_node.parents, vec![first.clone()], "working copy rebased onto the parent");
}

/// trunk ─ lower ─ upper, both bookmarked and pushed, in `root`
/// with `bare` as origin. Answers the two changes' ids.
fn pushed_pair(root: &Path, bare: &Path, backend: &JjBackend) -> (String, String) {
    let first = build_colocated_repo(root, backend);
    add_bare_origin(root, bare);
    let (lower, _) = record_change(root, backend, &first, "lower", &[("lower.txt", "l\n")]);
    let (upper, _) = record_change(root, backend, &lower, "upper", &[("upper.txt", "u\n")]);
    backend.create_bookmark(root, "lower", &lower).unwrap();
    backend.create_bookmark(root, "upper", &upper).unwrap();
    let names = ["main".to_owned(), "lower".to_owned(), "upper".to_owned()];
    backend.push_bookmarks(root, &names, None).unwrap();
    (lower, upper)
}

/// Someone pushes a branch on top of a published stack: a teammate,
/// or the same person from another clone. jj calls everything an
/// untracked remote bookmark contains immutable, so after the fetch
/// the whole stack is. It is still the user's stack: drawn in the
/// default view, one workstream, each change marked as held.
#[test]
fn a_stack_someone_else_built_on_is_held_not_gone() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);

    let before = backend.open(root).unwrap();
    assert!(before.nodes.iter().all(|n| !n.held));

    // Their branch arrives, on top of `upper`.
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    backend.git_fetch(root, None).unwrap();

    let snapshot = backend.open(root).unwrap();
    for id in [&lower, &upper] {
        let node = snapshot.nodes.iter().find(|n| n.id == *id).expect("still drawn");
        // jj's answer stands: nothing here may rewrite it by hand.
        assert_eq!(node.kind, NodeKind::Immutable, "{id}");
        assert!(node.held, "{id}");
        assert!(!node.is_settled(), "{id}");
    }
    assert!(matches!(
        backend.describe(root, &upper, "edited").unwrap_err(),
        BackendError::ImmutableChange(_)
    ));
    // Their commit is theirs: not drawn here, and not held.
    assert!(!snapshot.nodes.iter().any(|n| n.description == "theirs: on top"));
    // The stack is one workstream still, named by its bookmark.
    let stream = snapshot
        .workstreams
        .iter()
        .find(|ws| ws.node_ids.contains(&upper))
        .expect("the stack is a workstream");
    assert!(stream.node_ids.contains(&lower), "{:?}", stream.node_ids);
    // Trunk is settled history, as ever.
    let trunk = snapshot.nodes.iter().find(|n| n.bookmarks.contains(&"main".to_owned())).unwrap();
    assert!(trunk.is_settled() && !trunk.held);

    // In the Team view their commit is drawn too, as the immutable
    // context it is.
    let team = backend.open_with(root, &SnapshotView::Team).unwrap();
    let theirs = team.nodes.iter().find(|n| n.description == "theirs: on top").unwrap();
    assert!(theirs.is_settled());
    assert!(team.nodes.iter().find(|n| n.id == upper).unwrap().held);
}

/// Only a branch that rests on the user's work makes it held. A
/// teammate's branch the user built on is the other way round: their
/// commits are below the user's bookmark, and stay plain immutable
/// history. A second remote branch at the very commit of a local
/// bookmark holds it like one above.
#[test]
fn held_is_for_work_under_someone_elses_branch_not_over_it() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    backend.push_bookmarks(root, &["main".into()], None).unwrap();

    // A teammate's branch on trunk, and the user's change on top of it.
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    bare_commit(bare.path(), "their-base", &main_commit, "theirs: a base");
    backend.git_fetch(root, None).unwrap();
    let team = backend.open_with(root, &SnapshotView::Team).unwrap();
    let base = team.nodes.iter().find(|n| n.description == "theirs: a base").unwrap().id.clone();
    let (mine, _) = record_change(root, &backend, &base, "mine", &[("mine.txt", "m\n")]);
    backend.create_bookmark(root, "mine", &mine).unwrap();
    backend.push_bookmarks(root, &["mine".into()], None).unwrap();

    let snapshot = backend.open(root).unwrap();
    let base_node = snapshot.nodes.iter().find(|n| n.id == base).expect("drawn as the base");
    assert!(base_node.is_settled() && !base_node.held);
    let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
    assert_eq!(mine_node.kind, NodeKind::Mutable);

    // Another branch appears on the remote at the commit `mine` is on.
    let mine_commit = bare_branch(bare.path(), "mine").unwrap();
    git(bare.path(), &["update-ref", "refs/heads/copy-of-mine", &mine_commit]);
    backend.git_fetch(root, None).unwrap();
    let snapshot = backend.open(root).unwrap();
    let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
    assert_eq!(mine_node.kind, NodeKind::Immutable);
    assert!(mine_node.held);
    // The teammate's base under it is still theirs.
    assert!(!snapshot.nodes.iter().find(|n| n.id == base).unwrap().held);
}

/// What GitHub's squash merge leaves on the remote: one commit on
/// main with `commit`'s tree. `commit` must sit directly on main.
fn bare_squash(bare: &Path, commit: &str, message: &str) -> String {
    let tree = git(bare, &["rev-parse", &format!("{commit}^{{tree}}")]);
    let parent = bare_branch(bare, "main").unwrap();
    let squash = git(
        bare,
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &tree,
            "-p",
            &parent,
            "-m",
            message,
        ],
    );
    git(bare, &["update-ref", "refs/heads/main", &squash]);
    squash
}

/// Landing the bottom of a stack while someone else's pull request
/// sits on its top. The fetch that brings the squash brings their
/// branch too, and jj then calls what is left of the stack immutable.
/// It still has to move onto trunk; their commit must not be
/// rewritten on the way, and no copy of it may appear here.
#[test]
fn landing_moves_a_held_stack_and_leaves_someone_elses_commits_alone() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    let squash = bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    assert!(backend.open(root).unwrap().nodes.iter().find(|n| n.id == upper).unwrap().held);

    // A hand edit is refused as before; the landing's rebase is not.
    assert!(matches!(
        backend.rebase_change(root, &upper, &lower).unwrap_err(),
        BackendError::ImmutableChange(_)
    ));
    // Before that rebase, `upper` still sits on the landed commit. It
    // is the user's own, though their branch holds it: the sweep
    // stops for it as for any change of the user's, and does not take
    // it for someone else's commit that may stay behind.
    let err = backend
        .abandon_landed(root, std::slice::from_ref(&lower_commit))
        .unwrap_err();
    assert!(err.to_string().contains("on the landed commits"), "{err}");
    let outcome = backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    assert!(
        outcome.summary.ends_with(
            "; theirs@origin still builds on the commits this replaced and was left as it is"
        ),
        "{}",
        outcome.summary
    );

    let snapshot = backend.open(root).unwrap();
    let moved = snapshot.nodes.iter().find(|n| n.id == upper).unwrap();
    let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
    assert!(squash.starts_with(&parent.commit_id), "upper sits on the squash now");
    // Nothing holds it any more: their branch is on the old commits.
    assert_eq!(moved.kind, NodeKind::Mutable);
    assert!(!moved.held && !moved.is_divergent);
    // Their branch is where it was, on the commit they pushed, and
    // no visible commit here is a copy of theirs.
    assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/theirs"]), theirs);
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(
        !all.nodes.iter().any(|n| n.description == "theirs: on top"),
        "their commit is neither rewritten nor shown"
    );

    // The landed commit is swept although their branch still has it
    // in its history (which is all that makes it immutable now).
    let outcome = backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
    assert!(outcome.summary.starts_with("Abandoned"), "{}", outcome.summary);
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(!all.nodes.iter().any(|n| n.id == lower));
}

#[test]
fn landing_leaves_remote_descendants_beyond_the_graph_limit_on_their_original_commits() {
    let dir = tempfile::tempdir().unwrap();
    let settings = test_settings();
    let (_, repo) =
        pollster::block_on(Workspace::init_simple(&settings, dir.path(), DEFAULT)).unwrap();
    let root = repo.store().root_commit_id().clone();
    let mut tx = repo.start_transaction();
    let lower = write_commit(&mut tx, vec![root.clone()], "lower");
    let upper = write_commit(&mut tx, vec![lower.id().clone()], "upper");
    let trunk = write_commit(&mut tx, vec![root], "squash of lower");
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("upper"), RefTarget::normal(upper.id().clone()));
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(trunk.id().clone()));
    let mut tip = upper.id().clone();
    for n in 0..=MAX_MUTABLE_NODES {
        tip = write_commit(&mut tx, vec![tip], &format!("teammate {n}"))
            .id()
            .clone();
    }
    let remote = RemoteName::new("origin");
    let theirs = RefName::new("theirs").to_remote_symbol(remote);
    for (symbol, target, state) in [
        (RefName::new("main").to_remote_symbol(remote), trunk.id(), RemoteRefState::Tracked),
        (theirs, &tip, RemoteRefState::New),
    ] {
        tx.repo_mut().set_remote_bookmark(
            symbol,
            jj_lib::op_store::RemoteRef {
                target: RefTarget::normal(target.clone()),
                state,
            },
        );
    }
    pollster::block_on(tx.commit("fetch a long branch based on upper")).unwrap();

    let backend = test_backend();
    backend
        .rebase_onto_trunk(dir.path(), "origin", "main", &upper.id().hex(), &[lower.id().hex()])
        .unwrap();
    let (workspace, repo) = backend.load_repo_at_head(dir.path()).unwrap();
    let view = repo.view();
    assert_eq!(view.get_remote_bookmark(theirs).target.as_normal(), Some(&tip));
    let moved_id = view.get_local_bookmark(RefName::new("upper")).as_normal().unwrap();
    let moved = repo.store().get_commit(moved_id).unwrap();
    assert_eq!(moved.parent_ids(), std::slice::from_ref(trunk.id()));
    // No rewritten copy of any of the remote-only commits should be visible here.
    let copies = resolve_revset_text(&workspace, repo.as_ref(), r#"description(substring:"teammate")"#)
        .unwrap();
    assert!(pollster::block_on(copies.evaluate(repo.as_ref()).unwrap().is_empty()).unwrap());
}

/// Their commit moves only when something of the user's sits on it:
/// that work cannot stay behind, and it needs what it was built on.
#[test]
fn someone_elses_commit_the_user_built_on_moves_with_that_work() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    backend.git_fetch(root, None).unwrap();
    let team = backend.open_with(root, &SnapshotView::Team).unwrap();
    let theirs = team.nodes.iter().find(|n| n.description == "theirs: on top").unwrap().id.clone();
    let (mine, _) = record_change(root, &backend, &theirs, "mine on theirs", &[("m.txt", "m\n")]);
    bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();

    let outcome = backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    assert!(!outcome.summary.contains("left as"), "{}", outcome.summary);
    let snapshot = backend.open(root).unwrap();
    let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
    let below = snapshot.nodes.iter().find(|n| n.id == mine_node.parents[0]).unwrap();
    assert_eq!(below.description, "theirs: on top");
    assert_eq!(below.parents.as_slice(), std::slice::from_ref(&upper));
}

/// Their pull request was based on the branch that landed, beside
/// what is left of the stack. The sweep would abandon the landed
/// commit under their commit, and jj would rebase theirs onto what
/// was below it. The landed commit stays instead, as part of their
/// branch's history, and the sweep says so without failing.
#[test]
fn the_sweep_leaves_a_landed_commit_someone_elses_branch_sits_on() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &lower_commit, "theirs: beside upper");
    bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    backend.delete_bookmark(root, "lower").unwrap();

    let outcome = backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
    assert_eq!(outcome.operation_id, None, "nothing was recorded");
    assert!(
        outcome.summary.starts_with(crate::backend::LANDED_LEFT_IN_PLACE)
            && outcome.summary.ends_with("in place: theirs@origin still builds on it"),
        "{}",
        outcome.summary
    );
    // Asked by itself, the same answer: whose branch keeps the landed
    // commit. A commit that is part of trunk rests under none, and
    // neither does an id that names nothing here.
    assert_eq!(
        backend.branches_resting_on(root, std::slice::from_ref(&lower_commit)).unwrap(),
        ["theirs@origin"]
    );
    // Nor does anything rest on a commit of trunk's history, however
    // many branches were made on top of it since.
    let trunk_commit = bare_branch(bare.path(), "main").unwrap();
    bare_commit(bare.path(), "later", &trunk_commit, "later: started on trunk");
    backend.git_fetch(root, None).unwrap();
    assert!(backend.branches_resting_on(root, &[trunk_commit]).unwrap().is_empty());
    assert_eq!(
        backend.branches_resting_on(root, std::slice::from_ref(&lower_commit)).unwrap(),
        ["theirs@origin"]
    );
    assert!(backend
        .branches_resting_on(root, &["0123456789abcdef0123456789abcdef01234567".into()])
        .unwrap()
        .is_empty());
    // Their commit is as they pushed it, on the landed commit.
    assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/theirs"]), theirs);
    let team = backend.open_with(root, &SnapshotView::Team).unwrap();
    let theirs_node = team.nodes.iter().find(|n| n.description == "theirs: beside upper").unwrap();
    assert_eq!(theirs_node.parents.as_slice(), std::slice::from_ref(&lower));

    // A change of the user's own on a landed commit still stops the
    // sweep, as before: that one would lose what landed.
    let (_late, _) = record_change(root, &backend, &lower, "late", &[("late.txt", "x\n")]);
    let err = backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap_err();
    assert!(err.to_string().contains("on the landed commits"), "{err}");
}

/// A commit made on the remote by someone else: `parent`'s tree with
/// `file` set to `text`, on `branch`. Returns the full commit hex.
fn bare_file_commit(
    bare: &Path,
    branch: &str,
    parent: &str,
    message: &str,
    file: &str,
    text: &str,
) -> String {
    let piped = |args: &[&str], input: &str| -> String {
        use std::io::Write as _;
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(args)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .expect("git binary available");
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "git {args:?}");
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    let blob = piped(&["hash-object", "-w", "--stdin"], text);
    let mut entries: Vec<String> = git(bare, &["ls-tree", parent])
        .lines()
        .filter(|line| !line.ends_with(&format!("\t{file}")))
        .map(str::to_owned)
        .collect();
    entries.push(format!("100644 blob {blob}\t{file}"));
    let tree = piped(&["mktree"], &(entries.join("\n") + "\n"));
    let commit = git(
        bare,
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            message,
        ],
    );
    git(bare, &["update-ref", &format!("refs/heads/{branch}"), &commit]);
    commit
}

/// The user rewrote a change after someone else had built on it. The
/// fetch that brings their branch brings the old commit back into
/// view: the change now has two commits, and the old one is not the
/// user's to abandon. The snapshot says which kind of divergence
/// this is, and a landing's rebase goes on with the user's commit and
/// leaves their branch, and the old commit it keeps, where they are.
#[test]
fn an_old_copy_someone_elses_branch_keeps_is_not_the_users_divergence() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let old_upper = bare_branch(bare.path(), "upper").unwrap();
    // They build on `upper` as it is. The user amends it before
    // fetching, and publishes the amended one.
    let theirs = bare_file_commit(
        bare.path(),
        "theirs",
        &old_upper,
        "theirs: on top",
        "theirs.txt",
        "t\n",
    );
    backend.describe(root, &upper, "upper, amended").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();

    let amended = |snapshot: &RepoSnapshot| {
        snapshot
            .nodes
            .iter()
            .find(|n| n.description == "upper, amended")
            .cloned()
            .expect("the amended change is drawn")
    };
    let snapshot = backend.open(root).unwrap();
    let node = amended(&snapshot);
    // Two commits of one change, and the other is theirs to keep.
    assert!(node.is_divergent && node.old_copies_held && !node.diverged_here());
    assert_eq!(node.kind, NodeKind::Mutable);
    assert!(snapshot.nodes.iter().find(|n| n.id == lower).unwrap().held);
    // Their branch rests on the commit it was built on, and on that
    // one only: the amended commit is not in its history.
    let new_upper = bare_branch(bare.path(), "upper").unwrap();
    assert_ne!(new_upper, old_upper);
    assert_eq!(
        backend.branches_resting_on(root, std::slice::from_ref(&old_upper)).unwrap(),
        ["theirs@origin"]
    );
    assert!(backend
        .branches_resting_on(root, std::slice::from_ref(&new_upper))
        .unwrap()
        .is_empty());

    // `lower` lands and what is left moves onto trunk. Nothing here
    // pushes to their branch: it stays where its author left it, the
    // change still has two commits here, and ending that is still
    // theirs to do (by rebasing their branch, or deleting it).
    bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    let landed = std::slice::from_ref(&lower_commit);
    backend.rebase_onto_trunk(root, "origin", "main", &node.id, landed).unwrap();
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
    let snapshot = backend.open(root).unwrap();
    let node = amended(&snapshot);
    assert!(node.is_divergent && node.old_copies_held && !node.diverged_here());
    assert_eq!(node.kind, NodeKind::Mutable);
}

/// A commit can be immutable twice over: someone else's branch rests
/// on it, and it carries a tag. Leaving their branch out of the
/// reckoning must leave the tag standing: the change is settled, not
/// held, and a landing rewrites nothing under it. What is immutable
/// on account of their branch alone, above the tag, is still held.
/// (Found in review: a tagged change with someone's branch at the
/// same commit read as held, and the landing's rebase rewrote it.)
#[test]
fn a_tag_keeps_a_change_settled_whoever_else_rests_on_it() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let (top, _) = record_change(root, &backend, &upper, "top", &[("top.txt", "t\n")]);
    backend.create_bookmark(root, "top", &top).unwrap();
    backend.push_bookmarks(root, &["top".into()], None).unwrap();
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let top_commit = bare_branch(bare.path(), "top").unwrap();
    // On the remote: a tag on `upper`, someone's branch at that very
    // commit, and another at `top`'s.
    git(bare.path(), &["tag", "v1", &upper_commit]);
    git(bare.path(), &["update-ref", "refs/heads/copy-of-upper", &upper_commit]);
    git(bare.path(), &["update-ref", "refs/heads/copy-of-top", &top_commit]);
    backend.git_fetch(root, None).unwrap();

    let snapshot = backend.open(root).unwrap();
    let node = |id: &str| snapshot.nodes.iter().find(|n| n.id == id).cloned();
    let team = backend.open_with(root, &SnapshotView::Team).unwrap();
    for id in [&lower, &upper] {
        // Settled history is not drawn with the user's own changes.
        let found = node(id).or_else(|| team.nodes.iter().find(|n| n.id == *id).cloned());
        let found = found.expect("the tagged change is in view somewhere");
        assert_eq!(found.kind, NodeKind::Immutable, "{id}");
        assert!(!found.held && found.is_settled(), "{id}");
    }
    let top_node = node(&top).expect("the change above the tag is still the user's");
    assert!(top_node.held && !top_node.is_settled());

    // The landing's two mutations refuse the tagged changes.
    assert!(matches!(
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap_err(),
        BackendError::ImmutableChange(_)
    ));
    assert!(matches!(
        backend.abandon_landed(root, std::slice::from_ref(&upper_commit)).unwrap_err(),
        BackendError::ImmutableChange(_)
    ));
    // Nothing was rewritten: the tag and the branch are where they were.
    assert_eq!(bare_branch(bare.path(), "upper").unwrap(), upper_commit);
    let after = backend.open_with(root, &SnapshotView::Team).unwrap();
    let upper_after = after.nodes.iter().find(|n| n.id == upper).unwrap();
    assert!(upper_commit.starts_with(&upper_after.commit_id));
}

/// The same for whatever the user's own `immutable_heads()` names: a
/// change it makes immutable stays settled when someone else's branch
/// also rests on it. And a configuration that names every remote
/// branch some other way than jj's `untracked_remote_bookmarks()`
/// cannot be taken apart: under it nothing is held.
#[test]
fn what_the_users_immutable_heads_names_for_its_own_reasons_stays_settled() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    backend.git_fetch(root, None).unwrap();
    let held = |id: &str| {
        let snapshot = backend.open_with(root, &SnapshotView::Team).unwrap();
        snapshot.nodes.iter().find(|n| n.id == id).map(|n| n.held)
    };
    // jj's default: both are held by their branch.
    assert_eq!((held(&lower), held(&upper)), (Some(true), Some(true)));

    // The user's configuration protects `lower` as well.
    write_repo_config(
        root,
        "[revset-aliases]\n'immutable_heads()' = \
         'builtin_immutable_heads() | bookmarks(exact:\"lower\")'\n",
    );
    assert_eq!((held(&lower), held(&upper)), (Some(false), Some(true)));

    // Every remote branch, by another name: their branch cannot be
    // told from the user's reasons, and stays one of them.
    write_repo_config(
        root,
        "[revset-aliases]\n'immutable_heads()' = \
         'present(trunk()) | tags() | remote_bookmarks()'\n",
    );
    assert_eq!((held(&lower), held(&upper)), (Some(false), Some(false)));
}

/// A configuration can call jj's `untracked_remote_bookmarks` with an
/// argument: a remote, a name pattern. An alias cannot stand in for a
/// call with arguments, so their branches cannot be set aside in such
/// an `immutable_heads()`. Then nothing is taken apart: everything it
/// names is settled, nothing is held, and the repository opens as it
/// does for jj. (Found in review: once someone's branch had been
/// fetched onto a stack, every snapshot failed with a configuration
/// error.)
#[test]
fn untracked_remote_bookmarks_called_with_an_argument_leaves_everything_settled() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    backend.git_fetch(root, None).unwrap();

    for call in [
        "untracked_remote_bookmarks(remote=\"origin\")",
        "untracked_remote_bookmarks(\"theirs\")",
    ] {
        write_repo_config(
            root,
            &format!(
                "[revset-aliases]\n'immutable_heads()' = 'present(trunk()) | tags() | {call}'\n"
            ),
        );
        // Both views open, and the stack under their branch reads as
        // it does for jj: immutable, and not held.
        backend.open(root).unwrap_or_else(|err| panic!("{call}: {err}"));
        let team = backend
            .open_with(root, &SnapshotView::Team)
            .unwrap_or_else(|err| panic!("{call}: {err}"));
        for id in [&lower, &upper] {
            let node = team.nodes.iter().find(|n| n.id == *id).expect("in view");
            assert_eq!(node.kind, NodeKind::Immutable, "{call}: {id}");
            assert!(!node.held && node.is_settled(), "{call}: {id}");
        }
        // The landing's two mutations rewrite nothing under it.
        assert!(
            matches!(
                backend
                    .rebase_onto_trunk(
                        root,
                        "origin",
                        "main",
                        &upper,
                        std::slice::from_ref(&lower_commit)
                    )
                    .unwrap_err(),
                BackendError::ImmutableChange(_)
            ),
            "{call}"
        );
        assert!(
            matches!(
                backend.abandon_landed(root, std::slice::from_ref(&upper_commit)).unwrap_err(),
                BackendError::ImmutableChange(_)
            ),
            "{call}"
        );
    }
}

/// `untracked_remote_bookmarks()` can be an alias of the user's own,
/// standing in for jj's function. What it names is then the user's
/// reason like any other, and it is not set aside: a change it makes
/// immutable is settled, with or without someone's branch on it, and
/// a landing rewrites nothing under it. (Found in review: the user's
/// helper was replaced whole, the change read as held, and the
/// landing's rebase was let through.)
#[test]
fn a_helper_of_the_users_own_named_untracked_remote_bookmarks_is_not_set_aside() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    write_repo_config(
        root,
        "[revset-aliases]\n'untracked_remote_bookmarks()' = 'bookmarks(exact:\"upper\")'\n",
    );
    let settled = |when: &str| {
        let team = backend.open_with(root, &SnapshotView::Team).unwrap();
        for id in [&lower, &upper] {
            let node = team.nodes.iter().find(|n| n.id == *id).expect("in view");
            assert_eq!(node.kind, NodeKind::Immutable, "{when}: {id}");
            assert!(!node.held && node.is_settled(), "{when}: {id}");
        }
    };
    settled("before anyone else's branch");
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    backend.git_fetch(root, None).unwrap();
    settled("with their branch on it");

    assert!(matches!(
        backend
            .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
            .unwrap_err(),
        BackendError::ImmutableChange(_)
    ));
    assert!(matches!(
        backend.abandon_landed(root, std::slice::from_ref(&upper_commit)).unwrap_err(),
        BackendError::ImmutableChange(_)
    ));
}

/// Take `name@origin` over for pull request `number`, which is based
/// on `base`, with nothing said about where GitHub has its head.
fn take_over(
    backend: &JjBackend,
    root: &Path,
    name: &str,
    number: u64,
    author: Option<&str>,
    base: &str,
) -> Result<MutationOutcome, BackendError> {
    backend.take_over_branch(
        root,
        &TakeOverRequest {
            bookmark: name,
            remote: "origin",
            number,
            author,
            base,
            head: None,
        },
    )
}

/// A commit in a bare repository that adds or replaces `files` on top
/// of `parent`, as someone else would push it; `branch` is pointed at
/// it. Lines of `headers` go into the commit as they are (a
/// `change-id` for one, which is how jj tells a change it made).
fn bare_change(
    bare: &Path,
    branch: &str,
    parent: &str,
    message: &str,
    files: &[(&str, &str)],
    headers: &[&str],
) -> String {
    use std::io::Write as _;
    let index = tempfile::NamedTempFile::new().unwrap();
    let run = |args: &[&str], input: Option<&str>| -> String {
        let mut child = std::process::Command::new("git")
            .arg("-C")
            .arg(bare)
            .args(args)
            .env("GIT_INDEX_FILE", index.path())
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.unwrap_or_default().as_bytes())
            .unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "git {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    };
    std::fs::remove_file(index.path()).unwrap();
    run(&["read-tree", &format!("{parent}^{{tree}}")], None);
    for (path, text) in files {
        let blob = run(&["hash-object", "-w", "--stdin"], Some(text));
        run(
            &["update-index", "--add", "--cacheinfo", &format!("100644,{blob},{path}")],
            None,
        );
    }
    let tree = run(&["write-tree"], None);
    let who = "Upstream <upstream@example.com> 1700000000 +0000";
    let mut object = format!("tree {tree}\nparent {parent}\nauthor {who}\ncommitter {who}\n");
    for header in headers {
        object.push_str(header);
        object.push('\n');
    }
    object.push_str(&format!("\n{message}\n"));
    let commit = run(&["hash-object", "-t", "commit", "-w", "--stdin"], Some(&object));
    git(bare, &["update-ref", &format!("refs/heads/{branch}"), &commit]);
    commit
}

/// Someone opened a pull request on the stack, and it is taken over.
/// Their branch becomes a bookmark here at what the remote has, the
/// repository records for which pull request and whose, and nothing
/// is pushed. The changes under their branch, held until then, are
/// the user's to rewrite again: no branch of someone else's rests on
/// them any more.
#[test]
fn taking_over_a_branch_makes_it_a_bookmark_here_and_records_whose_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
    backend.git_fetch(root, None).unwrap();
    let before = backend.open(root).unwrap();
    assert!(before.taken_over.is_empty());
    assert!(before.nodes.iter().find(|n| n.id == upper).unwrap().held);
    assert!(before.bookmarks.iter().any(|b| b.name == "theirs" && !b.is_local && !b.tracked));

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!(
            "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, at {}, and nothing \
             was pushed",
            &theirs[..8]
        )
    );
    let after = backend.open(root).unwrap();
    assert_eq!(
        after.operations[0].description,
        "take over theirs@origin (pull request #9)"
    );
    assert_eq!(
        after.taken_over,
        [TakenOver {
            bookmark: "theirs".into(),
            remote: "origin".into(),
            number: 9,
            author: Some("kim".into()),
        }]
    );
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs").unwrap();
    assert!(bookmark.is_local && bookmark.tracked);
    assert_eq!(bookmark.sync, SyncState::Synced);
    // Theirs is a change like any other here, and what was held under
    // it is not held any more.
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.kind, NodeKind::Mutable);
    assert!(theirs.starts_with(&their_node.commit_id));
    let upper_node = after.nodes.iter().find(|n| n.id == upper).unwrap();
    assert_eq!(upper_node.kind, NodeKind::Mutable);
    assert!(!upper_node.held);
    // Nothing was pushed: the branch is where they left it.
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);

    // Taken already.
    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap_err();
    assert!(err.to_string().contains("is a bookmark here already"), "{err}");
    // A name that another bookmark here has is not their branch.
    bare_commit(bare.path(), "clash", &upper_commit, "theirs: another one");
    backend.create_bookmark(root, "clash", &upper).unwrap();
    backend.git_fetch(root, None).unwrap();
    let err = take_over(&backend, root, "clash", 10, None, "upper")
        .unwrap_err();
    assert!(
        err.to_string().contains("exists here and is not that branch"),
        "{err}"
    );
    // And one that is not on the remote at all.
    let err = take_over(&backend, root, "nowhere", 11, None, "upper")
        .unwrap_err();
    assert!(err.to_string().contains("there is no remote bookmark nowhere@origin"), "{err}");
}

/// From the take-over on, Jiji pushes to a branch someone else made.
/// Every such push carries what the last fetch saw as its lease: a
/// commit they pushed since is never overwritten, and the push says
/// that the branch moved.
#[test]
fn a_push_of_a_taken_over_branch_never_overwrites_what_they_pushed_since() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
    backend.git_fetch(root, None).unwrap();
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    // Their change is amended here...
    let snapshot = backend.open(root).unwrap();
    let change = snapshot
        .nodes
        .iter()
        .find(|n| n.description == "theirs: a helping change")
        .unwrap()
        .id
        .clone();
    backend.describe(root, &change, "theirs: a helping change, finished").unwrap();
    // ...and they push once more, which this repository has not seen.
    let again = bare_commit(bare.path(), "theirs", &theirs, "theirs: one more");

    let err = backend
        .push_bookmarks(root, &["theirs".into()], None)
        .unwrap_err();
    assert!(
        err.to_string().contains("theirs moved on the remote since the last fetch"),
        "{err}"
    );
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), again);

    // With nothing of theirs in between, the same push goes through,
    // and the commit keeps its author.
    git(bare.path(), &["update-ref", "refs/heads/theirs", &theirs]);
    backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
    let pushed = bare_branch(bare.path(), "theirs").unwrap();
    assert_ne!(pushed, theirs);
    assert_eq!(
        git(bare.path(), &["log", "-1", "--format=%an", &pushed]),
        git(bare.path(), &["log", "-1", "--format=%an", &theirs])
    );
}

/// Giving a branch back is the reverse of taking it over: it is no
/// bookmark here any more, the remote branch is not touched, and the
/// changes under it are held again. It is refused where it would
/// leave something behind: changes here that were never published, or
/// work of the user's own that sits on the branch.
#[test]
fn giving_a_branch_back_is_the_reverse_and_strands_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
    backend.git_fetch(root, None).unwrap();

    // Only what was taken over can be given back.
    let err = backend.give_back_branch(root, "upper", "origin", 9).unwrap_err();
    assert!(err.to_string().contains("was not taken over here"), "{err}");

    take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    // Still only that: a bookmark of the user's own is not given back
    // because another branch was taken over.
    let err = backend.give_back_branch(root, "upper", "origin", 9).unwrap_err();
    assert!(err.to_string().contains("was not taken over here"), "{err}");
    let outcome = backend.give_back_branch(root, "theirs", "origin", 9).unwrap();
    assert_eq!(
        outcome.summary,
        "Gave back \u{201c}theirs\u{201d}: it is no bookmark here any more, and \
         theirs@origin is as it was"
    );
    let after = backend.open(root).unwrap();
    assert_eq!(
        after.operations[0].description,
        "give back theirs@origin (pull request #9)"
    );
    assert!(after.taken_over.is_empty());
    assert!(after.bookmarks.iter().any(|b| b.name == "theirs" && !b.is_local && !b.tracked));
    assert!(!after.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local));
    assert!(after.nodes.iter().find(|n| n.id == upper).unwrap().held);
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
    // And a push of it from here is no longer possible at all.
    assert!(backend.push_bookmarks(root, &["theirs".into()], None).is_err());

    // Taken over again, and changed here without publishing.
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    let snapshot = backend.open(root).unwrap();
    let change = snapshot
        .nodes
        .iter()
        .find(|n| n.description == "theirs: a helping change")
        .unwrap()
        .id
        .clone();
    backend.describe(root, &change, "theirs: a helping change, finished").unwrap();
    let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
    assert!(
        err.to_string().contains("is not what origin has for it") && err.to_string().contains("Publish it"),
        "{err}"
    );
    // Published, it can go back. Unless work of the user's sits on it.
    backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
    let (mine, _) = record_change(root, &backend, &change, "mine: on theirs", &[("m.txt", "m\n")]);
    backend.create_bookmark(root, "mine", &mine).unwrap();
    let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
    assert!(
        err.to_string().contains("\u{201c}mine\u{201d} of yours sits on \u{201c}theirs\u{201d}"),
        "{err}"
    );
    assert_eq!(backend.open(root).unwrap().taken_over.len(), 1, "refused: still taken over");
    // Without its bookmark that change is still work of the user's.
    backend.delete_bookmark(root, "mine").unwrap();
    let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
    assert!(
        err.to_string().contains(&format!("{mine} of yours sits on \u{201c}theirs\u{201d}")),
        "{err}"
    );
    // Gone, what is left on the branch is a working copy with nothing
    // in it, and that is no work to strand.
    backend.abandon_change(root, &mine).unwrap();
    backend.give_back_branch(root, "theirs", "origin", 9).unwrap();
    assert!(backend.open(root).unwrap().taken_over.is_empty());
    // Given back, the record has forgotten it: tracked by hand
    // afterwards, the branch is a bookmark like any other of the
    // user's, and nothing says it was taken over.
    backend.track_bookmark(root, "theirs", "origin").unwrap();
    let by_hand = backend.open(root).unwrap();
    assert!(by_hand.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local && b.tracked));
    assert!(by_hand.taken_over.is_empty());
}

/// The record is not what a snapshot stands on. A record that cannot
/// be read shows nothing and the repository still opens; an entry
/// whose bookmark no longer tracks its branch is left over and is not
/// shown. The command that would change the record says what is wrong.
#[test]
fn the_record_of_taken_over_branches_never_stops_a_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
    backend.git_fetch(root, None).unwrap();
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);

    // Untracked by hand: the entry is left over.
    backend.untrack_bookmark(root, "theirs", "origin").unwrap();
    assert!(backend.open(root).unwrap().taken_over.is_empty());

    // Not a record at all.
    let record = root.join(".jj/repo/jiji/taken-over.json");
    assert!(record.exists());
    std::fs::write(&record, "not json").unwrap();
    assert!(backend.open(root).unwrap().taken_over.is_empty());
    bare_commit(bare.path(), "more", &upper_commit, "theirs: another");
    backend.git_fetch(root, None).unwrap();
    let err = take_over(&backend, root, "more", 10, None, "upper")
        .unwrap_err();
    assert!(err.to_string().contains("taken-over.json"), "{err}");
    assert!(!backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "more" && b.is_local));
}

/// Their branch was built on `upper` as it was then, and the user has
/// rewritten `upper` since: the branch carries the earlier copy. Taken
/// over as it is, that copy would sit under a bookmark here beside
/// the current one, the same change twice. So the take-over brings
/// their change onto the copy the user has now, here only, and says
/// so; the push that follows is an ordinary one, under the lease.
#[test]
fn taking_over_a_branch_built_on_an_earlier_copy_brings_it_onto_the_current_one() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let earlier = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &earlier, "theirs: a helping change");
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!(
            "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was \
             pushed. It was built on an earlier copy of {upper}, so its one change was \
             rebased onto \u{201c}upper\u{201d} as it is here, here only; the next Publish \
             pushes that"
        )
    );
    let after = backend.open(root).unwrap();
    // One copy of every change: nothing is divergent, and theirs sits
    // on `upper` as it is now.
    assert!(
        after.nodes.iter().all(|n| !n.is_divergent),
        "{:?}",
        after.nodes.iter().map(|n| (&n.id, n.is_divergent)).collect::<Vec<_>>()
    );
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    assert!(bookmark.tracked);
    assert_ne!(bookmark.sync, SyncState::Synced);
    assert_eq!(outcome.target_change.as_deref(), Some(bookmark.target.as_str()));
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    assert_eq!(their_node.kind, NodeKind::Mutable);
    assert_eq!(their_node.description, "theirs: a helping change");
    assert_eq!(after.taken_over.len(), 1);
    // Nothing was pushed: the branch is where they left it.
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
    // Unpublished, the rebase is a change here that giving back would
    // strand.
    let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
    assert!(err.to_string().contains("is not what origin has for it"), "{err}");

    // The publish that follows: their commit, on the user's current
    // one, with its author kept.
    backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
    let pushed = bare_branch(bare.path(), "theirs").unwrap();
    assert_ne!(pushed, theirs);
    assert_eq!(
        git(bare.path(), &["rev-parse", &format!("{pushed}^")]),
        bare_branch(bare.path(), "upper").unwrap()
    );
    assert_eq!(git(bare.path(), &["log", "-1", "--format=%an", &pushed]), "Upstream");

    // A branch that is at the earlier copy and has nothing of its own
    // is not taken over, and nothing is left behind.
    git(bare.path(), &["update-ref", "refs/heads/copycat", &earlier]);
    backend.git_fetch(root, None).unwrap();
    let err = take_over(&backend, root, "copycat", 10, None, "upper")
        .unwrap_err();
    assert!(
        err.to_string().contains("with nothing of its own on top: there is nothing to take over"),
        "{err}"
    );
    // Nor is one that is at a commit `upper` has: there is nothing in
    // it that is not the user's already.
    let current = bare_branch(bare.path(), "upper").unwrap();
    git(bare.path(), &["update-ref", "refs/heads/same", &current]);
    backend.git_fetch(root, None).unwrap();
    let err = take_over(&backend, root, "same", 12, None, "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Could not apply the change: same@origin has nothing that is not in \
         \u{201c}upper\u{201d} already: there is nothing to take over"
    );
    // Nor is one whose own change does not sit on the earlier copy in
    // one line (here a merge of it with another commit): there is no
    // one place to bring it to.
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let tree = git(bare.path(), &["rev-parse", &format!("{earlier}^{{tree}}")]);
    let knot = git(
        bare.path(),
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &tree,
            "-p",
            &earlier,
            "-p",
            &lower_commit,
            "-m",
            "theirs: a merge",
        ],
    );
    git(bare.path(), &["update-ref", "refs/heads/knot", &knot]);
    backend.git_fetch(root, None).unwrap();
    let err = take_over(&backend, root, "knot", 11, None, "upper")
        .unwrap_err();
    assert!(
        err.to_string().contains("is a merge: there is no one place to bring its changes to"),
        "{err}"
    );
    let after = backend.open(root).unwrap();
    assert!(!after
        .bookmarks
        .iter()
        .any(|b| ["copycat", "knot", "same"].contains(&b.name.as_str()) && b.is_local));
    assert_eq!(after.taken_over.len(), 1);
}

/// The same after a landing. The branch under theirs landed by squash,
/// and the landing rebased the rest of the stack onto trunk, leaving
/// their branch on the commits it replaced and out of view here. Taken
/// over then, their change comes onto `upper` as it is now, and the
/// landed commit and the earlier copy stay out of view.
#[test]
fn taking_over_after_the_branch_under_it_landed_brings_theirs_onto_the_stack() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    // The landing of `lower`, as Land runs it.
    let squash = bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.delete_bookmark(root, "lower").unwrap();
    backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
    let before = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(!before.nodes.iter().any(|n| n.description == "theirs: on top"));

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    assert!(
        outcome.summary.contains(&format!(
            "It was built on an earlier copy of {upper}, so its one change was rebased onto \
             \u{201c}upper\u{201d} as it is here, here only"
        )),
        "{}",
        outcome.summary
    );
    let after = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.description, "theirs: on top");
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    // `upper` sits on the squash, and the landed commit is not back.
    let upper_node = after.nodes.iter().find(|n| n.id == upper).unwrap();
    let on = after.nodes.iter().find(|n| n.id == upper_node.parents[0]).unwrap();
    assert!(squash.starts_with(&on.commit_id));
    assert!(!after.nodes.iter().any(|n| n.id == lower));
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
}

/// Their branch carries a copy of the user's change that was not made
/// here: someone rewrote it elsewhere. That is a second version of the
/// change, not an earlier one, and a take-over does not choose between
/// the two: it is refused, and nothing changes.
#[test]
fn a_branch_with_another_version_of_the_users_change_is_not_taken_over() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    // The same commit with other words: jj keeps a change's id in the
    // commit's header, so this is that change, rewritten elsewhere.
    let object = std::process::Command::new("git")
        .arg("-C")
        .arg(bare.path())
        .args(["cat-file", "commit", &upper_commit])
        .output()
        .unwrap();
    let object = String::from_utf8(object.stdout).unwrap();
    assert!(object.contains("\nchange-id "), "{object}");
    let mut write = std::process::Command::new("git")
        .arg("-C")
        .arg(bare.path())
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    write
        .stdin
        .take()
        .unwrap()
        .write_all(object.replace("upper", "upper, as someone else has it").as_bytes())
        .unwrap();
    let elsewhere = String::from_utf8(write.wait_with_output().unwrap().stdout)
        .unwrap()
        .trim()
        .to_owned();
    assert_ne!(elsewhere, upper_commit);
    bare_commit(bare.path(), "theirs", &elsewhere, "theirs: on their version");
    backend.git_fetch(root, None).unwrap();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin carries a copy of {upper} that is not \
             an earlier copy of the one here: there are two versions of that change, and \
             which one stands is yours to decide. Nothing was changed"
        )
    );
    let after = backend.open(root).unwrap();
    assert!(after.taken_over.is_empty());
    assert!(!after.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local));
}

/// A landing under their branch leaves their commits out of view
/// here. Where nothing of the user's has a current copy under them
/// (here the user dropped the change they were built on), there is
/// nowhere to bring them to. Taken over, they are in view again all
/// the same, on the commits they were pushed on: a bookmark brings
/// what it points at into view, and the take-over relies on that.
#[test]
fn a_take_over_brings_their_commits_back_into_view() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    backend.delete_bookmark(root, "upper").unwrap();
    backend.abandon_change(root, &upper).unwrap();
    let before = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(!before.nodes.iter().any(|n| n.description == "theirs: on top"));

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "main")
        .unwrap();
    assert!(
        outcome.summary.ends_with(&format!("at {}, and nothing was pushed", &theirs[..8])),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    assert_eq!(bookmark.sync, SyncState::Synced);
    let their_node = after
        .nodes
        .iter()
        .find(|n| n.id == bookmark.target)
        .expect("their change is drawn");
    assert_eq!(their_node.kind, NodeKind::Mutable);
    assert_eq!(their_node.description, "theirs: on top");
}

/// The record is about a branch on its remote. Untracking the bookmark
/// here leaves the branch theirs, and tracking it again takes it up
/// again. Once the branch is gone from the remote, deleted from here
/// or found deleted by a fetch, the record forgets it: a branch of
/// that name made later is the user's own.
#[test]
fn the_record_forgets_a_branch_once_it_is_gone_from_its_remote() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: a helping change");
    bare_commit(bare.path(), "more", &upper_commit, "theirs: another");
    backend.git_fetch(root, None).unwrap();
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper")
        .unwrap();
    take_over(&backend, root, "more", 10, Some("sam"), "upper")
        .unwrap();
    let taken = |backend: &JjBackend| -> Vec<u64> {
        backend.open(root).unwrap().taken_over.iter().map(|t| t.number).collect()
    };
    let recorded = || -> String {
        std::fs::read_to_string(root.join(".jj/repo/jiji/taken-over.json")).unwrap()
    };
    assert_eq!(taken(&backend), [9, 10]);

    // Untracked here: nothing to show, and the branch is still
    // theirs. A fetch in between changes nothing of that. Tracked
    // again, it is the taken-over branch it was.
    backend.untrack_bookmark(root, "theirs", "origin").unwrap();
    bare_commit(bare.path(), "unrelated", &upper_commit, "theirs: something else");
    backend.git_fetch(root, None).unwrap();
    assert_eq!(taken(&backend), [10]);
    assert!(recorded().contains("\"theirs\""), "{}", recorded());
    backend.track_bookmark(root, "theirs", "origin").unwrap();
    assert_eq!(taken(&backend), [9, 10]);

    // Deleted on the remote from here: its life is over.
    backend.delete_remote_bookmark(root, "theirs", "origin").unwrap();
    assert_eq!(bare_branch(bare.path(), "theirs"), None);
    assert!(!recorded().contains("\"theirs\""), "{}", recorded());
    // A branch of the user's own with that name, pushed and tracked,
    // is the user's own.
    backend.create_bookmark(root, "theirs", &upper).unwrap();
    backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
    let again = backend.open(root).unwrap();
    assert!(again.bookmarks.iter().any(|b| b.name == "theirs" && b.is_local && b.tracked));
    assert_eq!(taken(&backend), [10]);

    // Deleted on the remote by someone else, and found so by a fetch.
    git(bare.path(), &["update-ref", "-d", "refs/heads/more"]);
    backend.git_fetch(root, None).unwrap();
    assert!(!recorded().contains("\"more\""), "{}", recorded());
    assert!(taken(&backend).is_empty());
}

/// The stale pull request the tests below start from: `theirs` (#9)
/// was pushed on `upper`, and the user reworded `upper` afterwards
/// and pushed that. Answers the user's `upper`, the commit `upper`
/// was when they built on it, and their commit.
fn stale_theirs(root: &Path, bare: &Path, backend: &JjBackend) -> (String, String, String) {
    let (_lower, upper) = pushed_pair(root, bare, backend);
    let earlier = bare_branch(bare, "upper").unwrap();
    let theirs = bare_change(
        bare,
        "theirs",
        &earlier,
        "theirs: a helping change",
        &[("help.txt", "h\n")],
        &[],
    );
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();
    (upper, earlier, theirs)
}

/// What a refused take-over leaves: no bookmark, no record, and no
/// operation.
fn assert_nothing_was_taken(root: &Path, backend: &JjBackend, name: &str, last: &str) {
    let after = backend.open(root).unwrap();
    assert!(!after.bookmarks.iter().any(|b| b.name == name && b.is_local));
    assert!(after.bookmarks.iter().any(|b| b.name == name && !b.is_local && !b.tracked));
    assert!(after.taken_over.is_empty());
    assert!(!root.join(".jj/repo/jiji/taken-over.json").exists());
    assert_eq!(after.operations[0].id, last, "{}", after.operations[0].description);
}

/// Kim's #10 is built on kim's #9, and #9 is stale. Taking #9 over
/// rebases #9's change and nothing else: #10's commit is not this
/// take-over's, so it gets no copy here and its branch stays on the
/// commit it was pushed on. Taken over afterwards, #10 comes onto #9
/// as that is here.
#[test]
fn a_take_over_leaves_another_branch_built_on_theirs_exactly_as_it_is() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let earlier = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_change(
        bare.path(),
        "theirs",
        &earlier,
        "theirs: a helping change",
        &[("help.txt", "h\n")],
        &[],
    );
    let next =
        bare_change(bare.path(), "next", &theirs, "next: on theirs", &[("next.txt", "n\n")], &[]);
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.ends_with(
            "the next Publish pushes that. next@origin still builds on the commits this \
             replaced, and was left as it is"
        ),
        "{}",
        outcome.summary
    );
    let after = backend.open_with(root, &SnapshotView::All).unwrap();
    // No copy of #10's change was made here, and its branch is on the
    // commit it was pushed on.
    assert!(
        !after
            .nodes
            .iter()
            .any(|n| n.description == "next: on theirs" && n.kind == NodeKind::Mutable),
        "{:?}",
        after.nodes.iter().map(|n| (&n.description, &n.kind)).collect::<Vec<_>>()
    );
    assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/next"]), next);
    assert!(after.bookmarks.iter().any(|b| b.name == "next" && !b.is_local && !b.tracked));
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
    let their_change = after
        .bookmarks
        .iter()
        .find(|b| b.name == "theirs" && b.is_local)
        .unwrap()
        .target
        .clone();

    // #10 in its turn: built on the earlier copy of #9's change, it
    // comes onto the copy that is here.
    let outcome = take_over(&backend, root, "next", 10, Some("kim"), "theirs").unwrap();
    assert!(
        outcome.summary.contains(&format!(
            "It was built on an earlier copy of {their_change}, so its one change was rebased \
             onto \u{201c}theirs\u{201d} as it is here, here only"
        )),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
    assert_eq!(after.taken_over.iter().map(|t| t.number).collect::<Vec<_>>(), [9, 10]);
    let next_bookmark = after.bookmarks.iter().find(|b| b.name == "next" && b.is_local).unwrap();
    let next_node = after.nodes.iter().find(|n| n.id == next_bookmark.target).unwrap();
    assert_eq!(next_node.parents, std::slice::from_ref(&their_change));
    // Published, each is on the one below, with nothing between.
    backend
        .push_bookmarks(root, &["theirs".into(), "next".into()], None)
        .unwrap();
    assert_eq!(
        git(bare.path(), &["rev-parse", "next^"]),
        bare_branch(bare.path(), "theirs").unwrap()
    );
    assert_eq!(
        git(bare.path(), &["rev-parse", "theirs^"]),
        bare_branch(bare.path(), "upper").unwrap()
    );
}

/// Work of the user's own on that other branch could not stay behind
/// with it. The take-over is refused, with that work named and
/// nothing changed.
#[test]
fn a_take_over_does_not_move_another_branch_of_theirs_to_carry_the_users_work() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let earlier = bare_branch(bare.path(), "upper").unwrap();
    let theirs =
        bare_change(bare.path(), "theirs", &earlier, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
    bare_change(bare.path(), "next", &theirs, "next: on theirs", &[("next.txt", "n\n")], &[]);
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();
    // The user builds on #10.
    let team = backend.open_with(root, &SnapshotView::All).unwrap();
    let on_next = team.nodes.iter().find(|n| n.description == "next: on theirs").unwrap().id.clone();
    let (mine, _) = record_change(root, &backend, &on_next, "mine: on next", &[("m.txt", "m\n")]);
    backend.create_bookmark(root, "mine", &mine).unwrap();
    // That leaves a working copy on `mine`; it is parked elsewhere so
    // that the bookmark is all there is to name.
    backend.new_change(root, &lower).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Could not apply the change: theirs@origin has to be rebased to rest on \
         \u{201c}upper\u{201d} as it is here, and next@origin builds on it with work of yours \
         on top: \u{201c}mine\u{201d}. The rebase would leave that work on the commits it \
         replaces. Move it off first. Nothing was changed"
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);
}

/// A commit that is immutable for a reason of its own is not
/// rewritten because a take-over would like it elsewhere: here their
/// commit carries a tag. Refused with the commit named, from inside
/// the operation, and nothing of it is left: no bookmark and no
/// record.
#[test]
fn a_take_over_never_rewrites_what_is_immutable_for_a_reason_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let earlier = bare_branch(bare.path(), "upper").unwrap();
    let theirs =
        bare_change(bare.path(), "theirs", &earlier, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
    git(bare.path(), &["tag", "v1", &theirs]);
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin has to be rebased to rest on \
             \u{201c}upper\u{201d} as it is here, and {} \u{201c}theirs: a helping \
             change\u{201d} cannot be rewritten: it is immutable here for a reason of its own \
             (a tag, your immutable_heads(), or another branch that ends on it). Nothing was \
             changed",
            &theirs[..8]
        )
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);

    // The same for a commit that another branch of someone else's
    // ends on, inside theirs: it is that branch's too.
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let earlier = bare_branch(bare.path(), "upper").unwrap();
    let inner =
        bare_change(bare.path(), "theirs", &earlier, "theirs: first", &[("one.txt", "1\n")], &[]);
    bare_change(bare.path(), "theirs", &inner, "theirs: second", &[("two.txt", "2\n")], &[]);
    git(bare.path(), &["update-ref", "refs/heads/inner", &inner]);
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();
    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
    assert!(
        err.to_string().contains(&format!(
            "{} \u{201c}theirs: first\u{201d} cannot be rewritten: it is immutable here for \
             a reason of its own",
            &inner[..8]
        )),
        "{err}"
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);
}

/// Their commit added a file, the user's topic grew from it, and they
/// built on that topic. The user has moved the topic off their
/// commits since. Bringing their branch onto the topic as it is now
/// would leave those commits behind. The one that landed in the
/// meantime is on trunk, and that accounts for it. The other is
/// nowhere else: not in the topic, not on trunk. The next push would
/// take their file out of their branch. So nothing happens, and that
/// commit is named, alone. Once it has landed too, nothing is in the
/// way.
#[test]
fn a_take_over_that_would_leave_a_commit_of_theirs_behind_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    backend.push_bookmarks(root, &["main".into()], None).unwrap();
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    let landed_since = bare_change(
        bare.path(),
        "peer",
        &main_commit,
        "peer: lands in the meantime",
        &[("landed.txt", "l\n")],
        &[],
    );
    let peer = bare_change(
        bare.path(),
        "peer",
        &landed_since,
        "peer: a file of theirs",
        &[("peer.txt", "p\n")],
        &[],
    );
    backend.git_fetch(root, None).unwrap();
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let on_peer = all.nodes.iter().find(|n| n.description == "peer: a file of theirs").unwrap().id.clone();
    let (topic, _) = record_change(root, &backend, &on_peer, "topic", &[("topic.txt", "t\n")]);
    backend.create_bookmark(root, "topic", &topic).unwrap();
    backend.push_bookmarks(root, &["topic".into()], None).unwrap();
    let topic_commit = bare_branch(bare.path(), "topic").unwrap();
    // Their first commit lands, by squash, and the topic goes onto
    // that trunk, off their commits. All before their branch is seen.
    let on_trunk = bare_change(
        bare.path(),
        "main",
        &main_commit,
        "peer: lands in the meantime (#7)",
        &[("landed.txt", "l\n")],
        &[],
    );
    backend.git_fetch(root, None).unwrap();
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let trunk_node = all.nodes.iter().find(|n| on_trunk.starts_with(&n.commit_id)).unwrap().id.clone();
    backend.rebase_change(root, &topic, &trunk_node).unwrap();
    backend.push_bookmarks(root, &["topic".into()], None).unwrap();
    bare_change(bare.path(), "theirs", &topic_commit, "theirs: on topic", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "topic").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin cannot be brought onto \
             \u{201c}topic\u{201d} as it is here without leaving a commit behind: {} \
             \u{201c}peer: a file of theirs\u{201d}. It is under its changes, not in \
             \u{201c}topic\u{201d} and not on trunk, so the branch would lose it at the next \
             push. Nothing was changed",
            &peer[..8]
        )
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);

    // Their file lands as well. The topic stays where it is: what
    // accounts for the commit now is trunk as it is.
    bare_change(
        bare.path(),
        "main",
        &on_trunk,
        "peer: a file of theirs (#8)",
        &[("peer.txt", "p\n")],
        &[],
    );
    backend.git_fetch(root, None).unwrap();
    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "topic").unwrap();
    assert!(
        outcome.summary.contains("so its one change was rebased onto \u{201c}topic\u{201d}"),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.parents, std::slice::from_ref(&topic));
}

/// Their branch merges in a commit that sits beside its line. Moved,
/// the merge would keep that commit, and the earlier copy under it,
/// in its history: there is no one place to bring such a branch to,
/// and it is refused with both commits named.
#[test]
fn a_branch_whose_changes_are_not_one_line_is_not_brought_anywhere() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let earlier = bare_branch(bare.path(), "upper").unwrap();
    let on_line =
        bare_change(bare.path(), "theirs", &earlier, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
    let beside =
        bare_change(bare.path(), "side", &earlier, "theirs: beside", &[("side.txt", "s\n")], &[]);
    let tree = git(bare.path(), &["rev-parse", &format!("{on_line}^{{tree}}")]);
    let both = git(
        bare.path(),
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &tree,
            "-p",
            &on_line,
            "-p",
            &beside,
            "-m",
            "theirs: both",
        ],
    );
    git(bare.path(), &["update-ref", "refs/heads/theirs", &both]);
    git(bare.path(), &["update-ref", "-d", "refs/heads/side"]);
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin has to be rebased to rest on \
             \u{201c}upper\u{201d} as it is here, and {} \u{201c}theirs: both\u{201d} merges \
             in {} \u{201c}theirs: beside\u{201d}, which is beside its line: there is no one \
             place to bring its changes to. Nothing was changed",
            &both[..8],
            &beside[..8]
        )
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);
}

/// Their change sits on `upper` as it is now, and their branch merges
/// in the earlier copy of `upper` beside it. By its line the branch
/// rests on its base, and it carries the same change of the user's
/// twice all the same. Taken over as it is, that would be a divergent
/// change under a bookmark here; it cannot be rebased out of a merge
/// either. Refused, with the merge and the earlier copy named.
#[test]
fn a_branch_that_merges_in_an_earlier_copy_beside_its_line_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let earlier = bare_branch(bare.path(), "upper").unwrap();
    backend.describe(root, &upper, "upper, reworded since").unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    let current = bare_branch(bare.path(), "upper").unwrap();
    let on_line =
        bare_change(bare.path(), "theirs", &current, "theirs: a helping change", &[("help.txt", "h\n")], &[]);
    let tree = git(bare.path(), &["rev-parse", &format!("{on_line}^{{tree}}")]);
    let both = git(
        bare.path(),
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &tree,
            "-p",
            &on_line,
            "-p",
            &earlier,
            "-m",
            "theirs: with upper as it was",
        ],
    );
    git(bare.path(), &["update-ref", "refs/heads/theirs", &both]);
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin has to be rebased to rest on \
             \u{201c}upper\u{201d} as it is here, and {} \u{201c}theirs: with upper as it \
             was\u{201d} merges in {} \u{201c}upper\u{201d}, which is beside its line: there \
             is no one place to bring its changes to. Nothing was changed",
            &both[..8],
            &earlier[..8]
        )
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);
}

/// What landed is looked for where the user's stack left trunk, too.
/// That is where a landing put the stack, and it holds what landed
/// then as it landed. Here trunk has rewritten the landed line since,
/// and the user's own change above rewrites it as well: neither trunk
/// as it is nor the base as it is shows the landed commit any more,
/// and it is accounted for all the same.
#[test]
fn what_landed_is_found_where_the_stack_left_trunk_whatever_changed_since() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    let (lower, _) = record_change(root, &backend, &first, "lower", &[("lower.txt", "l\n")]);
    let (upper, _) = record_change(
        root,
        &backend,
        &lower,
        "upper",
        &[("lower.txt", "l, and upper's word\n"), ("upper.txt", "u\n")],
    );
    backend.create_bookmark(root, "lower", &lower).unwrap();
    backend.create_bookmark(root, "upper", &upper).unwrap();
    let names = ["main".to_owned(), "lower".to_owned(), "upper".to_owned()];
    backend.push_bookmarks(root, &names, None).unwrap();
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    // `lower` lands, and the stack goes onto the squash.
    let squash = bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.delete_bookmark(root, "lower").unwrap();
    backend.abandon_landed(root, std::slice::from_ref(&lower_commit)).unwrap();
    // Trunk goes on, over the very line that landed.
    bare_change(bare.path(), "main", &squash, "later: another word", &[("lower.txt", "rewritten\n")], &[]);
    bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.contains("so its one change was rebased onto \u{201c}upper\u{201d}"),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    assert!(!their_node.has_conflict);
}

/// The user folded `lower` into `upper`, the change above it, after
/// their branch was built on the two. What their branch carries of
/// `lower` is no earlier copy of anything by its id, and it is not on
/// trunk. Its content is in the base as it is, and that accounts for
/// it.
#[test]
fn a_change_folded_into_the_one_above_is_accounted_for_by_the_base() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend
        .squash_into(
            root,
            &lower,
            &[SplitSelection {
                path: "lower.txt".into(),
                hunks: None,
            }],
            &upper,
        )
        .unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.contains(&format!(
            "It was built on an earlier copy of {upper}, so its one change was rebased onto \
             \u{201c}upper\u{201d} as it is here, here only"
        )),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.description, "theirs: on top");
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
}

/// The change under theirs was amended after they built on it, and
/// landed then, by squash. What their branch carries of it is the
/// earlier copy: not in the stack any more, and not what trunk has.
/// Its later copy, made here, is what landed, and that accounts for
/// it: their change comes onto the stack and nothing is refused.
#[test]
fn a_change_that_was_amended_and_landed_since_is_accounted_for() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    // `lower` gets another line, which rebases `upper`; both are
    // pushed, and `lower` lands.
    backend.edit_change(root, &lower).unwrap();
    std::fs::write(root.join("lower.txt"), "l\nand more\n").unwrap();
    backend.refresh(root).unwrap();
    backend.new_change(root, &upper).unwrap();
    backend
        .push_bookmarks(root, &["lower".into(), "upper".into()], None)
        .unwrap();
    let landed = bare_branch(bare.path(), "lower").unwrap();
    bare_squash(bare.path(), &landed, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&landed))
        .unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.delete_bookmark(root, "lower").unwrap();
    backend.abandon_landed(root, std::slice::from_ref(&landed)).unwrap();
    // Their branch, on the stack as it was before all that.
    let theirs =
        bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.contains(&format!(
            "It was built on an earlier copy of {upper}, so its one change was rebased onto \
             \u{201c}upper\u{201d} as it is here, here only"
        )),
        "{}",
        outcome.summary
    );
    let after = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    assert!(!their_node.has_conflict);
    assert!(!after.nodes.iter().any(|n| n.id == lower));
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
}

/// A branch of two commits that landed as one squash is in trunk as
/// a whole. The first of the two alone is not: the second rewrote its
/// line. They are judged together, and their branch comes onto the
/// stack.
#[test]
fn commits_that_landed_as_one_squash_are_accounted_for_together() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    let (one, _) = record_change(root, &backend, &first, "lower, one", &[("f.txt", "one\n")]);
    let (two, _) = record_change(root, &backend, &one, "lower, two", &[("f.txt", "two\n")]);
    let (upper, _) = record_change(root, &backend, &two, "upper", &[("upper.txt", "u\n")]);
    backend.create_bookmark(root, "lower", &two).unwrap();
    backend.create_bookmark(root, "upper", &upper).unwrap();
    let names = ["main".to_owned(), "lower".to_owned(), "upper".to_owned()];
    backend.push_bookmarks(root, &names, None).unwrap();
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    let landed = bare_branch(bare.path(), "lower").unwrap();
    let squash = bare_squash(bare.path(), &landed, "lower (#1)");
    backend.git_fetch(root, None).unwrap();
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let on_squash = all.nodes.iter().find(|n| squash.starts_with(&n.commit_id)).unwrap().id.clone();
    backend.rebase_change(root, &upper, &on_squash).unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.delete_bookmark(root, "lower").unwrap();
    backend.abandon_changes(root, &[two.clone(), one.clone()]).unwrap();
    bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.contains("so its one change was rebased onto \u{201c}upper\u{201d}"),
        "{}",
        outcome.summary
    );
    let after = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent && !n.held));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
}

/// Two patches of theirs, and the first has landed on trunk since, as
/// an ordinary commit. The user's stack was moved onto that trunk. A
/// take-over replays what is theirs and not there yet: the first
/// patch comes out empty and is left out, so the published branch
/// holds it once.
#[test]
fn a_change_of_theirs_that_landed_already_is_not_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    let landed = bare_change(
        bare.path(),
        "main",
        &main_commit,
        "theirs: first (#8)",
        &[("first.txt", "1\n")],
        &[],
    );
    backend.git_fetch(root, None).unwrap();
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let on_landed = all.nodes.iter().find(|n| landed.starts_with(&n.commit_id)).unwrap().id.clone();
    backend.rebase_change(root, &lower, &on_landed).unwrap();
    backend
        .push_bookmarks(root, &["lower".into(), "upper".into()], None)
        .unwrap();
    let first =
        bare_change(bare.path(), "theirs", &built_on, "theirs: first", &[("first.txt", "1\n")], &[]);
    let second =
        bare_change(bare.path(), "theirs", &first, "theirs: second", &[("second.txt", "2\n")], &[]);
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert_eq!(
        outcome.summary,
        format!(
            "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was \
             pushed. It was built on an earlier copy of {upper}, so its one change was \
             rebased onto \u{201c}upper\u{201d} as it is here, here only; the next Publish \
             pushes that. One change was left out: \u{201c}upper\u{201d} holds it already"
        )
    );
    let after = backend.open(root).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.description, "theirs: second");
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), second);
    // Published: their first patch is in the history once, on trunk.
    backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
    assert_eq!(
        git(bare.path(), &["log", "--format=%s", "main..theirs"]),
        "theirs: second\nupper\nlower"
    );
}

/// A branch whose only change has landed has nothing left to take
/// over once that change is left out. It is refused, and nothing of
/// the attempt stays: no bookmark, no record, no operation.
#[test]
fn a_branch_whose_only_change_landed_already_has_nothing_to_take_over() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, _upper) = pushed_pair(root, bare.path(), &backend);
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    let landed = bare_change(
        bare.path(),
        "main",
        &main_commit,
        "theirs: first (#8)",
        &[("first.txt", "1\n")],
        &[],
    );
    backend.git_fetch(root, None).unwrap();
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let on_landed = all.nodes.iter().find(|n| landed.starts_with(&n.commit_id)).unwrap().id.clone();
    backend.rebase_change(root, &lower, &on_landed).unwrap();
    backend
        .push_bookmarks(root, &["lower".into(), "upper".into()], None)
        .unwrap();
    bare_change(bare.path(), "done", &built_on, "theirs: first", &[("first.txt", "1\n")], &[]);
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "done", 8, Some("kim"), "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Could not apply the change: everything done@origin has is in \u{201c}upper\u{201d} \
         already: there is nothing to take over"
    );
    assert_nothing_was_taken(root, &backend, "done", &last);
}

/// The same where trunk has their change under the id it has on
/// their branch, as a landing that keeps ids leaves it. In the same
/// form, it is left out, and nothing ends up twice. In another form,
/// replaying it would make the change divergent, and the take-over is
/// refused with their commit named and nothing changed.
#[test]
fn a_change_of_theirs_that_trunk_has_under_the_same_id_is_not_taken_twice() {
    let change_id = "change-id kkkkllllmmmmnnnnooooppppqqqqrrrr";
    let scenario = |landed_text: &str| {
        let dir = tempfile::tempdir().unwrap();
        let bare = tempfile::tempdir().unwrap();
        let backend = test_backend();
        let root = dir.path();
        build_colocated_repo(root, &backend);
        add_bare_origin(root, bare.path());
        backend.push_bookmarks(root, &["main".into()], None).unwrap();
        let main_commit = bare_branch(bare.path(), "main").unwrap();
        let first = bare_change(
            bare.path(),
            "theirs",
            &main_commit,
            "theirs: first",
            &[("first.txt", "1\n")],
            &[change_id],
        );
        bare_change(bare.path(), "theirs", &first, "theirs: second", &[("second.txt", "2\n")], &[]);
        // On trunk under the same id, in another commit.
        bare_change(
            bare.path(),
            "main",
            &main_commit,
            "theirs: first (#8)",
            &[("first.txt", landed_text)],
            &[change_id],
        );
        backend.git_fetch(root, None).unwrap();
        let last = backend.open(root).unwrap().operations[0].id.clone();
        let result = take_over(&backend, root, "theirs", 9, Some("kim"), "main");
        (dir, backend, first, last, result)
    };

    let (dir, backend, _first, _last, result) = scenario("1\n");
    assert_eq!(
        result.unwrap().summary,
        "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was pushed. \
         It carried a change that trunk has already, so its one change was rebased onto \
         \u{201c}main\u{201d} as it is here, here only; the next Publish pushes that. One \
         change was left out: \u{201c}main\u{201d} holds it already"
    );
    let after = backend.open(dir.path()).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.description, "theirs: second");

    let (dir, backend, first, last, result) = scenario("as it landed\n");
    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "Could not apply the change: theirs@origin has a change that \u{201c}main\u{201d} \
             has already, in another form: {} \u{201c}theirs: first\u{201d}. Which of the two \
             stands is yours to decide. Nothing was changed",
            &first[..8]
        )
    );
    assert_nothing_was_taken(dir.path(), &backend, "theirs", &last);
}

/// Whose a commit is, is told from the pull request's base, and a
/// bookmark that happens to sit on their head changes nothing of it:
/// here the one a review fetch leaves. The stale branch is brought
/// onto its base all the same.
#[test]
fn a_review_bookmark_on_their_head_does_not_make_their_commits_the_users() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (upper, _earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let their_node = all
        .nodes
        .iter()
        .find(|n| n.description == "theirs: a helping change")
        .unwrap()
        .id
        .clone();
    backend.create_bookmark(root, "pr/9", &their_node).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.contains("rebased onto \u{201c}upper\u{201d} as it is here"),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.parents, std::slice::from_ref(&upper));
}

/// The base has gone on since their branch was built: the user added
/// a change to `upper`. Their branch sits beside that change, in the
/// middle of `upper`, and published from there it would be a part of
/// some other stack than the one its pull request names. It is
/// brought onto `upper` as it is.
#[test]
fn a_branch_whose_base_has_gone_on_is_brought_onto_it() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    let (more, _) = record_change(root, &backend, &upper, "upper, part two", &[("two.txt", "2\n")]);
    backend.move_bookmark(root, "upper", &more).unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    let one =
        bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
    bare_change(bare.path(), "theirs", &one, "theirs: and more", &[("more.txt", "m\n")], &[]);
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert_eq!(
        outcome.summary,
        "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was pushed. \
         \u{201c}upper\u{201d} has gone on since it was built, so its 2 changes were rebased \
         onto \u{201c}upper\u{201d} as it is here, here only; the next Publish pushes that"
    );
    let after = backend.open(root).unwrap();
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let top = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(top.description, "theirs: and more");
    let bottom = after.nodes.iter().find(|n| n.id == top.parents[0]).unwrap();
    assert_eq!(bottom.description, "theirs: on top");
    assert_eq!(bottom.parents, std::slice::from_ref(&more));
}

/// Their pull request names `upper` as its base, and their branch
/// reaches `upper` only through the second parent of a merge: by
/// first parents, the line a stack follows, it sits on trunk. There
/// is no one place to bring a merge to, so it is refused rather than
/// taken over into some other stack.
#[test]
fn a_branch_that_reaches_its_base_only_beside_its_line_is_not_taken_over() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    let tree = git(bare.path(), &["rev-parse", &format!("{upper_commit}^{{tree}}")]);
    let knot = git(
        bare.path(),
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &tree,
            "-p",
            &main_commit,
            "-p",
            &upper_commit,
            "-m",
            "theirs: upper, merged into trunk",
        ],
    );
    git(bare.path(), &["update-ref", "refs/heads/theirs", &knot]);
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin has to be rebased to rest on \
             \u{201c}upper\u{201d} as it is here, and its bottom change {} \u{201c}theirs: \
             upper, merged into trunk\u{201d} is a merge: there is no one place to bring its \
             changes to. Nothing was changed",
            &knot[..8]
        )
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);
}

/// A branch with more commits than a take-over reads is not judged
/// by the ones it did read: it is refused.
#[test]
fn a_branch_too_long_to_check_is_not_taken_over() {
    use std::io::Write as _;
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_upper, earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
    // 501 commits of theirs on the earlier copy.
    let mut stream = String::new();
    for index in 0..501 {
        let message = format!("theirs: step {index}");
        stream.push_str("commit refs/heads/long\n");
        stream.push_str("committer Upstream <upstream@example.com> 1700000000 +0000\n");
        stream.push_str(&format!("data {}\n{message}\n", message.len()));
        if index == 0 {
            stream.push_str(&format!("from {earlier}\n"));
        }
        let text = format!("{index}\n");
        stream.push_str(&format!("M 100644 inline long.txt\ndata {}\n{text}\n", text.len()));
    }
    let mut import = std::process::Command::new("git")
        .arg("-C")
        .arg(bare.path())
        .args(["fast-import", "--quiet"])
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    import.stdin.take().unwrap().write_all(stream.as_bytes()).unwrap();
    assert!(import.wait().unwrap().success());
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "long", 10, Some("kim"), "upper").unwrap_err();
    assert_eq!(
        err.to_string(),
        "Could not apply the change: long@origin has more than 500 commits that are not in \
         \u{201c}upper\u{201d}: too many to check that taking it over loses nothing"
    );
    let after = backend.open(root).unwrap();
    assert!(!after.bookmarks.iter().any(|b| b.name == "long" && b.is_local));
    assert_eq!(after.operations[0].id, last);
}

/// The user squashed `upper` into `lower` after their branch was
/// built on it. Their branch still carries `upper` as a commit of its
/// own, and replayed it would come back, empty, under their change.
/// What comes out empty is in the base already and is left out.
#[test]
fn a_change_the_user_squashed_away_does_not_come_back_with_their_branch() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (lower, upper) = pushed_pair(root, bare.path(), &backend);
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    bare_change(bare.path(), "theirs", &built_on, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.squash_change(root, &upper).unwrap();
    backend
        .push_bookmarks(root, &["lower".into(), "upper".into()], None)
        .unwrap();
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert_eq!(
        outcome.summary,
        format!(
            "Took over \u{201c}theirs\u{201d}: it is a bookmark here now, and nothing was \
             pushed. It was built on an earlier copy of {lower}, so its one change was \
             rebased onto \u{201c}upper\u{201d} as it is here, here only; the next Publish \
             pushes that. One change was left out: \u{201c}upper\u{201d} holds it already"
        )
    );
    let after = backend.open(root).unwrap();
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let their_node = after.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(their_node.description, "theirs: on top");
    assert_eq!(their_node.parents, std::slice::from_ref(&lower));
}

/// A later copy of a commit, made here, accounts for it only when
/// that copy has reached the base or trunk. Here the user took their
/// file out of a local copy of their commit and discarded that edit:
/// the copy changes nothing, so it would be "in" trunk wherever one
/// asked, and it has reached nowhere. Their commit is still the only
/// place their file is, and the take-over is refused and names it.
#[test]
fn a_copy_of_their_commit_that_was_emptied_here_and_discarded_accounts_for_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    backend.push_bookmarks(root, &["main".into()], None).unwrap();
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    let peer = bare_change(
        bare.path(),
        "peer",
        &main_commit,
        "peer: a file of theirs",
        &[("peer.txt", "p\n")],
        &[],
    );
    backend.git_fetch(root, None).unwrap();
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let on_peer = all.nodes.iter().find(|n| n.description == "peer: a file of theirs").unwrap().id.clone();
    let (topic, _) = record_change(root, &backend, &on_peer, "topic", &[("topic.txt", "t\n")]);
    backend.create_bookmark(root, "topic", &topic).unwrap();
    backend.push_bookmarks(root, &["topic".into()], None).unwrap();
    let topic_commit = bare_branch(bare.path(), "topic").unwrap();
    backend.rebase_change(root, &topic, &first).unwrap();
    backend.push_bookmarks(root, &["topic".into()], None).unwrap();
    // Their commit, edited here as `--ignore-immutable` allows: the
    // file is taken out, and the edit is thrown away.
    write_repo_config(
        root,
        "[revset-aliases]\n'immutable_heads()' = 'present(trunk())'\n",
    );
    backend.edit_change(root, &on_peer).unwrap();
    std::fs::remove_file(root.join("peer.txt")).unwrap();
    backend.refresh(root).unwrap();
    backend.new_change(root, &topic).unwrap();
    backend.abandon_change(root, &on_peer).unwrap();
    write_repo_config(root, "");
    bare_change(bare.path(), "theirs", &topic_commit, "theirs: on topic", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();
    let last = backend.open(root).unwrap().operations[0].id.clone();

    let err = take_over(&backend, root, "theirs", 9, Some("kim"), "topic").unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin cannot be brought onto \
             \u{201c}topic\u{201d} as it is here without leaving a commit behind: {} \
             \u{201c}peer: a file of theirs\u{201d}. It is under its changes, not in \
             \u{201c}topic\u{201d} and not on trunk, so the branch would lose it at the next \
             push. Nothing was changed",
            &peer[..8]
        )
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);
}

/// A bookmark here that sits on their changes counts as the user's
/// and is rebased with them: a branch of the user's own, or the
/// bookmark a review fetch left on a pull request that was built on
/// theirs. The rebase is not of their pull request alone then, and
/// its result names what went along.
#[test]
fn a_take_over_names_the_bookmarks_here_that_were_rebased_with_it() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_upper, _earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    let their_node = all
        .nodes
        .iter()
        .find(|n| n.description == "theirs: a helping change")
        .unwrap()
        .id
        .clone();
    let (mine, _) = record_change(root, &backend, &their_node, "mine: on theirs", &[("m.txt", "m\n")]);
    backend.create_bookmark(root, "mine", &mine).unwrap();
    backend.create_bookmark(root, "pr/12", &mine).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.ends_with(
            "the next Publish pushes that. \u{201c}mine\u{201d} and \u{201c}pr/12\u{201d} sit \
             on it and were rebased with it, here only"
        ),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    let theirs = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    let mine_node = after.nodes.iter().find(|n| n.id == mine).unwrap();
    assert_eq!(mine_node.parents, std::slice::from_ref(&theirs.target));
    assert!(after.nodes.iter().all(|n| !n.is_divergent));
}

/// A rebase can leave conflicts, and a take-over that made one says
/// so, before a publish finds them.
#[test]
fn a_take_over_says_when_its_rebase_left_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let built_on = bare_branch(bare.path(), "upper").unwrap();
    bare_change(
        bare.path(),
        "theirs",
        &built_on,
        "theirs: another word",
        &[("upper.txt", "theirs\n")],
        &[],
    );
    backend.edit_change(root, &upper).unwrap();
    std::fs::write(root.join("upper.txt"), "mine\n").unwrap();
    backend.refresh(root).unwrap();
    backend.new_change(root, &upper).unwrap();
    backend.push_bookmarks(root, &["upper".into()], None).unwrap();
    backend.git_fetch(root, None).unwrap();

    let outcome = take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(
        outcome.summary.ends_with(
            "the next Publish pushes that. One change was left with conflicts: resolve it \
             before you publish"
        ),
        "{}",
        outcome.summary
    );
    let after = backend.open(root).unwrap();
    let bookmark = after.bookmarks.iter().find(|b| b.name == "theirs" && b.is_local).unwrap();
    assert!(after.nodes.iter().find(|n| n.id == bookmark.target).unwrap().has_conflict);
}

/// The branch that is taken over is the pull request as GitHub has
/// it. A fetch can succeed and not bring it, and its author can push
/// in between: a branch that is not at the pull request's head is
/// refused, with what to do.
#[test]
fn a_take_over_refuses_a_branch_that_is_not_where_the_pull_request_is() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs =
        bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();
    // They push once more, and this repository does not fetch it.
    let pushed_since =
        bare_change(bare.path(), "theirs", &theirs, "theirs: one more", &[("more.txt", "m\n")], &[]);
    let last = backend.open(root).unwrap().operations[0].id.clone();
    let request = |head| TakeOverRequest {
        bookmark: "theirs",
        remote: "origin",
        number: 9,
        author: Some("kim"),
        base: "upper",
        head,
    };

    let err = backend.take_over_branch(root, &request(Some(&pushed_since))).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: theirs@origin is at {} here, and #9 was at {} on \
             GitHub when this was planned: the fetch did not bring it, or it was pushed to \
             since. Fetch that branch (jj git fetch --branch theirs) and take it over again",
            &theirs[..8],
            &pushed_since[..8]
        )
    );
    assert_nothing_was_taken(root, &backend, "theirs", &last);
    // At the head GitHub names, in full or abbreviated, it is taken.
    backend.take_over_branch(root, &request(Some(&theirs[..10]))).unwrap();
    assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);
}

/// A take-over that rebased their branch is here only until the next
/// Publish. When its author pushes once more before that, the fetch
/// brings their new commit on the branch as it was: the bookmark is
/// conflicted, and the earlier copies are back in view under a branch
/// that is a bookmark here now, so the user's own `upper` reads as
/// divergent too. The way out the refusals name works: their new
/// commit goes onto the branch as it is here, the bookmark onto that,
/// and the earlier copies are abandoned. What is published then is
/// every change once, theirs on the user's current ones.
#[test]
fn a_push_of_theirs_after_a_rebasing_take_over_is_brought_together_by_rebasing_it() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_upper, _earlier, theirs) = stale_theirs(root, bare.path(), &backend);
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    let more =
        bare_change(bare.path(), "theirs", &theirs, "theirs: one more", &[("more.txt", "m\n")], &[]);
    backend.git_fetch(root, None).unwrap();

    let snapshot = backend.open_with(root, &SnapshotView::All).unwrap();
    let conflict = snapshot
        .conflicts
        .iter()
        .find(|c| c.id == "bookmark-theirs")
        .expect("the bookmark is conflicted");
    let here = conflict.targets[0].clone();
    let node = |description: &str, with_bookmark: bool| {
        snapshot
            .nodes
            .iter()
            .find(|n| n.description == description && n.bookmarks.is_empty() != with_bookmark)
            .unwrap_or_else(|| panic!("{description} {with_bookmark}"))
    };
    // The user's own change is here twice, and so is theirs.
    assert!(node("upper, reworded since", true).diverged_here());
    let earlier_upper = node("upper", false);
    assert!(earlier_upper.diverged_here());
    let earlier_theirs = node("theirs: a helping change", false);
    assert!(earlier_theirs.diverged_here());
    let their_new = node("theirs: one more", true).id.clone();
    assert!(more.starts_with(&node("theirs: one more", true).commit_id));

    // Rebase their new commit onto the branch as it is here, point
    // the bookmark at the result, abandon the earlier copies.
    backend.rebase_change(root, &their_new, &here).unwrap();
    backend.move_bookmark(root, "theirs", &their_new).unwrap();
    backend
        .abandon_changes(root, &[earlier_theirs.id.clone(), earlier_upper.id.clone()])
        .unwrap();
    let after = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(after.conflicts.is_empty(), "{:?}", after.conflicts);
    assert!(
        after.nodes.iter().all(|n| !n.is_divergent),
        "{:?}",
        after.nodes.iter().map(|n| (&n.id, &n.description, n.is_divergent)).collect::<Vec<_>>()
    );
    // The push goes through under the lease on what was fetched, and
    // the branch is their two changes on `upper` as it is now.
    backend.push_bookmarks(root, &["theirs".into()], None).unwrap();
    assert_eq!(
        git(bare.path(), &["log", "--format=%s", "main..theirs"]),
        "theirs: one more\ntheirs: a helping change\nupper, reworded since\nlower"
    );
    assert_eq!(
        git(bare.path(), &["rev-parse", "theirs~2"]),
        bare_branch(bare.path(), "upper").unwrap()
    );
}

/// The state a landing must not go through: a stale branch of theirs
/// made a bookmark as it is (tracked by hand, without the take-over).
/// The earlier copy of the user's change sits in their branch, under
/// a bookmark of this repository, and both copies read as divergent
/// here. Publish refuses to push such a change, and Land refuses a
/// stack that holds one.
#[test]
fn a_stale_branch_tracked_by_hand_holds_a_change_that_is_divergent_here() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_upper, earlier, _theirs) = stale_theirs(root, bare.path(), &backend);
    // Before: the earlier copy is only what their branch still has.
    let before = backend.open(root).unwrap();
    let upper_node = before.nodes.iter().find(|n| n.description == "upper, reworded since").unwrap();
    assert!(!upper_node.diverged_here());

    backend.track_bookmark(root, "theirs", "origin").unwrap();
    let snapshot = backend.open(root).unwrap();
    let their_node = snapshot.nodes.iter().find(|n| n.bookmarks == ["theirs"]).unwrap();
    let under_theirs = snapshot.nodes.iter().find(|n| n.id == their_node.parents[0]).unwrap();
    assert!(earlier.starts_with(&under_theirs.commit_id));
    assert_eq!(under_theirs.description, "upper");
    assert!(under_theirs.diverged_here());
    let upper_node = snapshot.nodes.iter().find(|n| n.description == "upper, reworded since").unwrap();
    assert!(upper_node.diverged_here());
}

/// A repository can be set to fetch only some branches from a remote,
/// and then a fetch that succeeds leaves their branch where it was
/// seen last. The fetch a take-over makes names the branch, so it
/// comes all the same, and the take-over is of the pull request as
/// GitHub has it.
#[test]
fn a_fetch_for_a_take_over_brings_the_branch_whatever_the_repository_fetches() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs =
        bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();
    write_repo_config(root, "[remotes.origin]\nfetch-bookmarks = \"main\"\n");
    let pushed_since =
        bare_change(bare.path(), "theirs", &theirs, "theirs: one more", &[("more.txt", "m\n")], &[]);
    let seen = |root: &Path| git(root, &["rev-parse", "refs/remotes/origin/theirs"]);

    // An ordinary fetch succeeds, and their branch is where it was.
    backend.git_fetch(root, Some(&["origin".to_owned()])).unwrap();
    assert_eq!(seen(root), theirs);
    backend.git_fetch_branch(root, "origin", "theirs").unwrap();
    assert_eq!(seen(root), pushed_since);
    backend
        .take_over_branch(
            root,
            &TakeOverRequest {
                bookmark: "theirs",
                remote: "origin",
                number: 9,
                author: Some("kim"),
                base: "upper",
                head: Some(&pushed_since),
            },
        )
        .unwrap();
    // A branch the remote does not have is no error of the fetch.
    backend.git_fetch_branch(root, "origin", "no-such-branch").unwrap();
}

/// A remote can turn a push down by a rule of its own: a protected
/// branch, a hook, here a rule against rewriting. The branch is where
/// the last fetch saw it and nobody pushed to it, and the refusal
/// says that, with the remote's reason. It is not told as a branch
/// that moved, which for a branch that was taken over would read as
/// its author having pushed again.
#[test]
fn a_push_the_remote_turned_down_is_not_told_as_a_branch_that_moved() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs =
        bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    let change = backend
        .open(root)
        .unwrap()
        .bookmarks
        .iter()
        .find(|b| b.name == "theirs" && b.is_local)
        .unwrap()
        .target
        .clone();
    backend.describe(root, &change, "theirs: on top, reworded").unwrap();
    git(bare.path(), &["config", "receive.denyNonFastForwards", "true"]);

    let err = backend
        .push_bookmarks(root, &["theirs".into()], None)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("origin turned down the push of theirs")
            && err.contains("the branch is where the last fetch saw it"),
        "{err}"
    );
    assert!(!err.contains("moved on the remote"), "{err}");
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
}

/// Giving back removes the bookmark here, and a bookmark that another
/// remote follows too would then be a deletion waiting for the next
/// push there. It is refused until that is undone. So is giving back
/// for another pull request than the one the branch was taken over
/// for, and giving back while a change of the user's with something
/// in it sits on the branch.
#[test]
fn giving_back_refuses_what_would_delete_or_strand_or_is_not_what_was_taken() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs =
        bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
    // Another branch of someone else's sits on theirs throughout. It
    // is no work of the user's, and never what stops a give-back.
    bare_change(bare.path(), "next", &theirs, "next: on theirs", &[("next.txt", "n\n")], &[]);
    add_bare_remote(root, bare.path(), "other");
    backend.git_fetch(root, None).unwrap();
    backend.git_fetch(root, Some(&["other".to_owned()])).unwrap();
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();

    // Another pull request's number.
    let err = backend.give_back_branch(root, "theirs", "origin", 12).unwrap_err();
    assert!(
        err.to_string().contains("was taken over for #9, not for #12"),
        "{err}"
    );
    // Followed on a second remote.
    backend.track_bookmark(root, "theirs", "other").unwrap();
    let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
    assert_eq!(
        err.to_string(),
        "Could not apply the change: \u{201c}theirs\u{201d} follows theirs@other too: given \
         back, the next push there would delete that branch. Stop following it there first \
         (jj bookmark untrack theirs@other)"
    );
    assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);
    backend.untrack_bookmark(root, "theirs", "other").unwrap();
    // A working copy on the branch with something in it.
    let their_change = backend
        .open(root)
        .unwrap()
        .bookmarks
        .iter()
        .find(|b| b.name == "theirs" && b.is_local)
        .unwrap()
        .target
        .clone();
    backend.new_change(root, &their_change).unwrap();
    std::fs::write(root.join("mine.txt"), "m\n").unwrap();
    let working_copy = backend.refresh(root).unwrap().working_copy;
    let err = backend.give_back_branch(root, "theirs", "origin", 9).unwrap_err();
    assert_eq!(
        err.to_string(),
        format!(
            "Could not apply the change: {working_copy} of yours sits on \
             \u{201c}theirs\u{201d}: given back, that work would rest on someone else's \
             branch. Move it off first, or keep \u{201c}theirs\u{201d}"
        )
    );
    // With nothing in it, it is no work to strand.
    std::fs::remove_file(root.join("mine.txt")).unwrap();
    backend.refresh(root).unwrap();
    backend.give_back_branch(root, "theirs", "origin", 9).unwrap();
    assert!(backend.open(root).unwrap().taken_over.is_empty());
    assert_eq!(bare_branch(bare.path(), "theirs").unwrap(), theirs);
}

/// The app and the command are two processes with one record. Each
/// holds the record's lock from its read to its write, so one waits
/// for the other and neither writes a list that lacks the other's
/// entry.
#[test]
fn a_change_to_the_record_waits_for_one_that_is_under_way() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    pushed_pair(root, bare.path(), &backend);
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_change(bare.path(), "theirs", &upper_commit, "theirs: on top", &[("help.txt", "h\n")], &[]);
    backend.git_fetch(root, None).unwrap();
    let record_dir = root.join(".jj/repo/jiji");
    std::fs::create_dir_all(&record_dir).unwrap();
    let lock = jj_lib::lock::FileLock::lock(record_dir.join("taken-over.lock")).unwrap();
    let held_for = std::time::Duration::from_millis(400);
    let holder = std::thread::spawn(move || {
        std::thread::sleep(held_for);
        drop(lock);
    });
    let started = std::time::Instant::now();
    take_over(&backend, root, "theirs", 9, Some("kim"), "upper").unwrap();
    assert!(started.elapsed() >= held_for, "{:?}", started.elapsed());
    holder.join().unwrap();
    assert_eq!(backend.open(root).unwrap().taken_over.len(), 1);
}

/// Where nothing is taken apart, settled is what jj calls immutable
/// and no more. Here the user's own helper names nothing, so their
/// commit, which the user built on and bookmarked above, is mutable
/// for jj. The landing's rebase then moves the stack as jj would, their
/// commit with the work that sits on it, and does not stop half-way
/// over a commit that only jj's default would have protected.
#[test]
fn under_a_helper_of_the_users_own_nothing_is_refused_that_jj_allows() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    write_repo_config(
        root,
        "[revset-aliases]\n'untracked_remote_bookmarks()' = 'none()'\n",
    );
    backend.git_fetch(root, None).unwrap();
    let team = backend.open_with(root, &SnapshotView::Team).unwrap();
    let theirs = team.nodes.iter().find(|n| n.description == "theirs: on top").unwrap().id.clone();
    let (mine, _) = record_change(root, &backend, &theirs, "mine on theirs", &[("m.txt", "m\n")]);
    backend.create_bookmark(root, "mine", &mine).unwrap();
    bare_squash(bare.path(), &lower_commit, "lower (#1)");
    backend.git_fetch(root, None).unwrap();

    backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    let snapshot = backend.open(root).unwrap();
    let mine_node = snapshot.nodes.iter().find(|n| n.id == mine).unwrap();
    let below = snapshot.nodes.iter().find(|n| n.id == mine_node.parents[0]).unwrap();
    assert_eq!(below.description, "theirs: on top");
    assert_eq!(below.parents.as_slice(), std::slice::from_ref(&upper));
}

/// Whose commits are someone else's is read from the repository, not
/// through a helper the user may have redefined. Here the user's own
/// `untracked_remote_bookmarks()` names nothing, so their branch makes
/// nothing immutable and the stack lands as plain mutable work. Their
/// commit is still theirs: the landing's rebase does not rewrite it.
#[test]
fn someone_elses_commits_are_told_by_the_repository_not_by_the_users_helper() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let (_lower, upper) = pushed_pair(root, bare.path(), &backend);
    let lower_commit = bare_branch(bare.path(), "lower").unwrap();
    let upper_commit = bare_branch(bare.path(), "upper").unwrap();
    let theirs = bare_commit(bare.path(), "theirs", &upper_commit, "theirs: on top");
    bare_squash(bare.path(), &lower_commit, "lower (#1)");
    write_repo_config(
        root,
        "[revset-aliases]\n'untracked_remote_bookmarks()' = 'none()'\n",
    );
    backend.git_fetch(root, None).unwrap();
    let node = backend.open(root).unwrap().nodes.into_iter().find(|n| n.id == upper).unwrap();
    assert_eq!(node.kind, NodeKind::Mutable);

    let outcome = backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    assert!(
        outcome.summary.ends_with(
            "; theirs@origin still builds on the commits this replaced and was left as it is"
        ),
        "{}",
        outcome.summary
    );
    assert_eq!(git(root, &["rev-parse", "refs/remotes/origin/theirs"]), theirs);
    let all = backend.open_with(root, &SnapshotView::All).unwrap();
    assert!(
        !all.nodes.iter().any(|n| n.description == "theirs: on top"),
        "their commit is neither rewritten nor shown"
    );
}

#[test]
fn team_view_draws_untracked_remote_branches() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());

    // Publish trunk, then a teammate grows a branch on it out-of-band.
    // The fetch imports it as an untracked remote bookmark.
    backend
        .push_bookmarks(dir.path(), &["main".into()], None)
        .unwrap();
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    bare_commit(bare.path(), "teammate-topic", &main_commit, "teammate: new API");
    backend.git_fetch(dir.path(), None).unwrap();

    // The default view hides it: untracked remote bookmarks are
    // immutable, off every workstream.
    let default = backend.open(dir.path()).unwrap();
    assert!(
        !default.nodes.iter().any(|n| n.description == "teammate: new API"),
        "default view stays workstreams-only"
    );

    // The Team lens draws it as the immutable context it is, and the
    // default set still rides along.
    let team = backend.open_with(dir.path(), &SnapshotView::Team).unwrap();
    assert_eq!(team.view, SnapshotView::Team);
    let teammate = team
        .nodes
        .iter()
        .find(|n| n.description == "teammate: new API")
        .expect("teammate branch drawn");
    assert_eq!(teammate.kind, NodeKind::Immutable);
    assert!(
        team.nodes.iter().any(|n| n.id == team.working_copy),
        "own work still drawn"
    );

    // Mine draws only this user's commits — the teammate's stays out.
    let mine = backend.open_with(dir.path(), &SnapshotView::Mine).unwrap();
    assert!(
        !mine.nodes.iter().any(|n| n.description == "teammate: new API"),
        "mine() excludes the teammate's work"
    );
    assert!(
        mine.nodes.iter().any(|n| n.description == "first change"),
        "mine() includes own landed work"
    );
}

fn assert_unique_node_ids(snapshot: &RepoSnapshot) {
    let mut seen = HashSet::new();
    for node in &snapshot.nodes {
        assert!(seen.insert(node.id.as_str()), "node id {} drawn twice", node.id);
    }
}

/// The commit a node id resolves to, as every backend request sees it.
fn resolved_commit_id(root: &Path, node_id: &str) -> String {
    let (_, repo) = test_backend().load_repo_at_head(root).unwrap();
    resolve_change_commit(&repo, node_id).unwrap().id().hex()
}

/// Amending a pushed branch leaves its remote bookmark on the hidden
/// pre-rewrite commit, and the Team lens draws both under one change
/// id. The hidden one keys by commit id, as the CLI addresses it: node
/// ids stay unique (the graph's keyed rows refuse duplicates, which
/// blanked the workbench) and each id reads back its own commit.
#[test]
fn hidden_remote_targets_key_by_commit_id() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());
    std::fs::write(dir.path().join("feature.txt"), "one\n").unwrap();
    let feature = backend.refresh(dir.path()).unwrap().working_copy;
    backend.describe(dir.path(), &feature, "feature: first cut").unwrap();
    backend.create_bookmark(dir.path(), "feature", &feature).unwrap();
    backend.new_change(dir.path(), &feature).unwrap();
    backend
        .push_bookmarks(dir.path(), &["main".into(), "feature".into()], None)
        .unwrap();
    backend.describe(dir.path(), &feature, "feature: amended").unwrap();

    let team = backend.open_with(dir.path(), &SnapshotView::Team).unwrap();
    assert_unique_node_ids(&team);
    let amended = node_by_description(&team, "feature: amended");
    let pushed = node_by_description(&team, "feature: first cut");
    assert_eq!(amended.id, feature, "the visible commit keeps its change id");
    assert_eq!(pushed.change_id, feature);
    assert_eq!(pushed.id, pushed.commit_id, "the hidden commit keys by commit id");
    assert!(!pushed.is_divergent, "a hidden copy is not divergence");
    for node in [amended, pushed] {
        assert!(resolved_commit_id(dir.path(), &node.id).starts_with(&node.commit_id));
    }
}

/// A trunk commit rewritten locally (how a reconciled concurrent
/// operation once rebased trunk) leaves a `trunk()` pinned to the
/// remote on the hidden original while the rewrite is drawn as mutable
/// work. The default view draws both; they must not collide.
#[test]
fn hidden_trunk_target_keys_by_commit_id() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    write_repo_config(
        dir.path(),
        "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
         [revset-aliases]\n'trunk()' = 'main@origin'\n",
    );
    add_bare_origin(dir.path(), bare.path());
    backend
        .push_bookmarks(dir.path(), &["main".into()], None)
        .unwrap();
    {
        let (_write, _workspace, repo) = backend.load_repo_for_write(dir.path()).unwrap();
        let commit = resolve_change_commit(&repo, &first).unwrap();
        let mut tx = repo.start_transaction();
        pollster::block_on(
            tx.repo_mut()
                .rewrite_commit(&commit)
                .block_on()
                .set_description("first change (rewritten)")
                .write(),
        )
        .unwrap();
        pollster::block_on(tx.repo_mut().rebase_descendants()).unwrap();
        pollster::block_on(tx.commit("rewrite trunk underneath its remote")).unwrap();
    }

    let snapshot = backend.open(dir.path()).unwrap();
    assert_unique_node_ids(&snapshot);
    let rewritten = node_by_description(&snapshot, "first change (rewritten)");
    let remote = node_by_description(&snapshot, "first change");
    assert_eq!(rewritten.id, first);
    assert_eq!(rewritten.kind, NodeKind::Mutable);
    assert_eq!(remote.id, remote.commit_id);
    assert_eq!(remote.kind, NodeKind::Immutable);
    assert!(resolved_commit_id(dir.path(), &remote.id).starts_with(&remote.commit_id));
}

#[test]
fn bookmarks_report_remote_only_tracked_and_merged() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());
    backend
        .push_bookmarks(dir.path(), &["main".into()], None)
        .unwrap();

    // A local bookmark pointing at trunk itself: its work has landed,
    // so it reads merged — cleanup, not loss. Trunk never does.
    backend.create_bookmark(dir.path(), "landed", &first).unwrap();

    // A branch pushed by plain git that jj never tracked: the refresh
    // imports it as a remote-only, untracked entry.
    let first_commit = {
        let snapshot = backend.open(dir.path()).unwrap();
        snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
    };
    let full_first = git(dir.path(), &["rev-parse", &first_commit]);
    git(
        dir.path(),
        &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/alice-topic")],
    );
    let snapshot = backend.refresh(dir.path()).unwrap();

    let main = snapshot.bookmarks.iter().find(|b| b.name == "main").unwrap();
    assert!(main.is_local && main.tracked && main.is_trunk);
    assert!(!main.is_merged, "trunk itself never reads merged");
    assert_eq!(main.target_description, "first change");
    assert_eq!(main.target_author, "Test User");
    assert!(!main.target_timestamp.is_empty());

    let landed = snapshot.bookmarks.iter().find(|b| b.name == "landed").unwrap();
    assert!(landed.is_local && !landed.tracked);
    assert_eq!(landed.sync, SyncState::LocalOnly);
    assert!(landed.is_merged, "a bookmark on trunk has landed");

    let alice = snapshot
        .bookmarks
        .iter()
        .find(|b| b.name == "alice-topic")
        .expect("remote-only bookmark reported");
    assert!(!alice.is_local && !alice.tracked);
    assert_eq!(alice.remote.as_deref(), Some("origin"));
    assert_eq!(alice.sync, SyncState::RemoteOnly);
    assert!(alice.is_merged, "it points at trunk's commit");
    assert_eq!(alice.target_description, "first change");

    // The working copy's undescribed draft has no bookmark; nothing
    // else invented entries.
    assert_eq!(snapshot.bookmarks.len(), 3);
}

/// A local `main` that fell behind `main@origin` keeps the trunk mark
/// in the bookmark list, on the old commit, while jj's `trunk()` is
/// the remote's. `trunk_target` names the latter, and each commit
/// lists the remote bookmarks on it, so the two can be told apart and
/// a branch that exists only on a remote has a name on its commit.
#[test]
fn the_snapshot_tells_a_stale_local_trunk_from_the_remotes() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let upstream = tempfile::tempdir().unwrap();
    let fork = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    write_repo_config(
        root,
        "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
         [revset-aliases]\n'trunk()' = 'main@origin'\n",
    );
    add_bare_origin(root, bare.path());
    add_bare_remote(root, upstream.path(), "upstream");
    add_bare_remote(root, fork.path(), "fork");
    for remote in ["origin", "upstream", "fork"] {
        backend
            .push_bookmarks(root, &["main".into()], Some(remote))
            .unwrap();
    }
    // A branch someone pushed that is no bookmark here.
    let first_commit = {
        let snapshot = backend.open(root).unwrap();
        snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
    };
    let full_first = git(root, &["rev-parse", &first_commit]);
    git(
        root,
        &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/alice-topic")],
    );

    // In step: one commit is trunk under both names. Its remote
    // bookmarks are every remote's, tracked or not, by name, and for
    // one name `origin` first, `upstream` next, then the others; the
    // colocated repository's own `main@git` is not one of them.
    let snapshot = backend.refresh(root).unwrap();
    assert_eq!(snapshot.trunk_target.as_deref(), Some(first.as_str()));
    let trunk = snapshot.nodes.iter().find(|n| n.id == first).unwrap();
    assert_eq!(trunk.bookmarks, ["main"]);
    assert_eq!(
        trunk.remote_bookmarks,
        ["alice-topic@origin", "main@origin", "main@upstream", "main@fork"]
    );
    let wc = snapshot.nodes.iter().find(|n| n.id == snapshot.working_copy).unwrap();
    assert!(wc.remote_bookmarks.is_empty());

    // The remote's main moves on and a fetch brings it; the local
    // main is then moved back to where it was.
    let remote_first = bare_branch(bare.path(), "main").unwrap();
    let landed = bare_commit(bare.path(), "main", &remote_first, "landed on the remote");
    backend.git_fetch(root, Some(&["origin".to_owned()])).unwrap();
    backend.move_bookmark(root, "main", &first).unwrap();

    let snapshot = backend.open(root).unwrap();
    let marked = snapshot.bookmarks.iter().find(|b| b.is_trunk).unwrap();
    assert!(marked.is_local, "the local main is the bookmark marked as trunk");
    assert_eq!(marked.target, first, "and it sits on the old commit");
    let ahead = node_by_description(&snapshot, "landed on the remote");
    assert!(landed.starts_with(&ahead.commit_id));
    assert_eq!(
        snapshot.trunk_target.as_deref(),
        Some(ahead.id.as_str()),
        "trunk() is the remote's commit"
    );
    // Trunk's commit carries trunk's bare name, as before, and the
    // remote bookmark that is really on it.
    assert_eq!(ahead.bookmarks, ["main"]);
    assert_eq!(ahead.remote_bookmarks, ["main@origin"]);
    let behind = snapshot.nodes.iter().find(|n| n.id == first).unwrap();
    assert_eq!(behind.bookmarks, ["main"]);
    assert_eq!(
        behind.remote_bookmarks,
        ["alice-topic@origin", "main@upstream", "main@fork"]
    );
    for node in &snapshot.nodes {
        assert!(
            node.remote_bookmarks.iter().all(|name| !name.ends_with("@git")),
            "{:?}",
            node.remote_bookmarks
        );
    }
}

/// The feature branch `feature`, published, with one commit of the
/// user's on it. Answers that change's id.
fn published_feature(root: &Path, bare: &Path, backend: &JjBackend) -> String {
    let first = build_colocated_repo(root, backend);
    add_bare_origin(root, bare);
    let files = [("feature.txt", "f\n")];
    let (feature, _) = record_change(root, backend, &first, "feature", &files);
    backend.create_bookmark(root, "feature", &feature).unwrap();
    let names = ["main".to_owned(), "feature".to_owned()];
    backend.push_bookmarks(root, &names, None).unwrap();
    feature
}

fn bookmark_named(root: &Path, backend: &JjBackend, name: &str) -> BookmarkState {
    let snapshot = backend.open(root).unwrap();
    snapshot.bookmarks.into_iter().find(|b| b.name == name && b.is_local).unwrap()
}

/// A teammate's commit on the shared branch that a fetch brought and
/// the local bookmark does not have under it: pushing the bookmark
/// would drop it from the branch, and the snapshot says so whether
/// the bookmark sits behind that commit or beside it, and whether or
/// not the view draws the commit.
#[test]
fn a_bookmark_says_when_its_remote_holds_a_fetched_commit_it_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let feature = published_feature(root, bare.path(), &backend);
    let state = || {
        let bookmark = bookmark_named(root, &backend, "feature");
        (bookmark.sync, bookmark.remote_has_unmerged)
    };
    assert_eq!(state(), (SyncState::Synced, false));

    // Their commit arrives, and the tracked bookmark follows it:
    // nothing is missing.
    let published = bare_branch(bare.path(), "feature").unwrap();
    let theirs = bare_commit(bare.path(), "feature", &published, "theirs");
    backend.git_fetch(root, None).unwrap();
    assert_eq!(state(), (SyncState::Synced, false));

    // Moved back here, the bookmark is behind a commit it lacks.
    backend.move_bookmark(root, "feature", &feature).unwrap();
    assert_eq!(state(), (SyncState::Behind, true));
    // A lens that shows only the user's own commits does not draw
    // theirs, and the bookmark says the same.
    let mine_only = backend.open_with(root, &SnapshotView::Mine).unwrap();
    assert!(!mine_only.nodes.iter().any(|n| n.description == "theirs"));
    let bookmark = mine_only.bookmarks.iter().find(|b| b.name == "feature").unwrap();
    assert!(bookmark.remote_has_unmerged);

    // On a commit of the user's own beside theirs, it lacks it still.
    let (mine, _) = record_change(root, &backend, &feature, "mine", &[("mine.txt", "m\n")]);
    backend.move_bookmark(root, "feature", &mine).unwrap();
    assert_eq!(state(), (SyncState::Diverged, true));

    // Rebased onto theirs, the bookmark has it in its history.
    let theirs_id = {
        let (_workspace, repo) = backend.load_repo_at_head(root).unwrap();
        let commit = resolve_change_commit(&repo, &theirs[..12]).unwrap();
        node_id(repo.as_ref(), &commit)
    };
    backend.rebase_change(root, &mine, &theirs_id).unwrap();
    assert_eq!(state(), (SyncState::Ahead, false));
}

/// Amending a pushed commit leaves the remote on the version it was
/// pushed as, which the bookmark's history does not hold. That is not
/// a commit a push would lose: it is the one the push replaces.
#[test]
fn a_pushed_commit_amended_here_is_not_something_the_remote_holds_unmerged() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let feature = published_feature(root, bare.path(), &backend);

    backend.describe(root, &feature, "feature, amended").unwrap();
    let bookmark = bookmark_named(root, &backend, "feature");
    assert_eq!(bookmark.sync, SyncState::Diverged, "the remote is on the old version");
    assert!(!bookmark.remote_has_unmerged);

    // The same with their commit on top when it was amended: the
    // whole of what the remote has was rewritten here.
    backend.push_bookmarks(root, &["feature".into()], None).unwrap();
    let published = bare_branch(bare.path(), "feature").unwrap();
    bare_commit(bare.path(), "feature", &published, "theirs");
    backend.git_fetch(root, None).unwrap();
    backend.describe(root, &feature, "feature, amended twice").unwrap();
    let bookmark = bookmark_named(root, &backend, "feature");
    assert_eq!(bookmark.sync, SyncState::Diverged);
    assert!(!bookmark.remote_has_unmerged);
}

#[test]
fn track_untrack_and_delete_remote_bookmarks() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let first = build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());
    backend
        .push_bookmarks(dir.path(), &["main".into()], None)
        .unwrap();

    // A teammate's branch arrives untracked via plain git + refresh.
    let first_commit = {
        let snapshot = backend.open(dir.path()).unwrap();
        snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
    };
    let full_first = git(dir.path(), &["rev-parse", &first_commit]);
    for branch in ["shared", "bob-old"] {
        git(
            dir.path(),
            &["push", "--quiet", "origin", &format!("{full_first}:refs/heads/{branch}")],
        );
    }
    backend.refresh(dir.path()).unwrap();

    // Track: the entry becomes an ordinary tracked local bookmark.
    let outcome = backend.track_bookmark(dir.path(), "shared", "origin").unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, "Tracking shared@origin");
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "track remote bookmark shared@origin"
    );
    let shared = snapshot.bookmarks.iter().find(|b| b.name == "shared").unwrap();
    assert!(shared.is_local && shared.tracked);
    assert_eq!(shared.sync, SyncState::Synced);

    // Tracking again, or a bookmark that does not exist, refuses.
    let err = backend.track_bookmark(dir.path(), "shared", "origin").unwrap_err();
    assert!(err.to_string().contains("already tracked"), "{err}");
    let err = backend.track_bookmark(dir.path(), "nope", "origin").unwrap_err();
    assert!(err.to_string().contains("no remote bookmark"), "{err}");

    // Untrack: the local bookmark stays, the remote ref reads
    // remote-only again.
    let outcome = backend.untrack_bookmark(dir.path(), "shared", "origin").unwrap();
    assert_eq!(outcome.summary, "Stopped tracking shared@origin");
    let snapshot = backend.open(dir.path()).unwrap();
    let (locals, remotes): (Vec<_>, Vec<_>) = snapshot
        .bookmarks
        .iter()
        .filter(|b| b.name == "shared")
        .partition(|b| b.is_local);
    assert_eq!(locals.len(), 1);
    assert_eq!(locals[0].sync, SyncState::LocalOnly);
    assert!(!locals[0].tracked);
    assert_eq!(remotes.len(), 1);
    assert_eq!(remotes[0].sync, SyncState::RemoteOnly);
    let err = backend.untrack_bookmark(dir.path(), "shared", "origin").unwrap_err();
    assert!(err.to_string().contains("is not tracked"), "{err}");

    // Delete on the remote: works from the untracked state (the CLI
    // dance — track, delete local, push the deletion).
    let outcome = backend
        .delete_remote_bookmark(dir.path(), "shared", "origin")
        .unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, "Deleted shared on origin");
    assert!(bare_branch(bare.path(), "shared").is_none(), "remote branch gone");
    let snapshot = backend.open(dir.path()).unwrap();
    assert!(
        !snapshot.bookmarks.iter().any(|b| b.name == "shared"),
        "no local or remote entry survives"
    );

    // And from the pure remote-only state, with no local bookmark ever.
    backend
        .delete_remote_bookmark(dir.path(), "bob-old", "origin")
        .unwrap();
    assert!(bare_branch(bare.path(), "bob-old").is_none());
    let snapshot = backend.open(dir.path()).unwrap();
    assert!(!snapshot.bookmarks.iter().any(|b| b.name == "bob-old"));
    let err = backend
        .delete_remote_bookmark(dir.path(), "bob-old", "origin")
        .unwrap_err();
    assert!(err.to_string().contains("no remote bookmark"), "{err}");
}

#[test]
fn fetch_resolves_remotes_like_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let bare_upstream = tempfile::tempdir().unwrap();
    let bare_mirror = tempfile::tempdir().unwrap();
    let backend = test_backend();
    build_colocated_repo(dir.path(), &backend);

    // A sole remote is fetched whatever its name (the CLI's
    // fetch-from-the-only-remote rule).
    add_bare_remote(dir.path(), bare_upstream.path(), "upstream");
    backend
        .push_bookmarks(dir.path(), &["main".into()], Some("upstream"))
        .unwrap();
    let seed = bare_branch(bare_upstream.path(), "main").unwrap();
    bare_commit(bare_upstream.path(), "main", &seed, "upstream: one");
    let outcome = backend.git_fetch(dir.path(), None).unwrap();
    assert_eq!(outcome.summary, "Fetched 1 bookmark update from upstream");
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "fetch from git remote(s) upstream"
    );

    // With several remotes and no `git.fetch`, the CLI falls back to
    // the literal name "origin" — which does not exist here, so there
    // is nothing to fetch from.
    add_bare_remote(dir.path(), bare_mirror.path(), "mirror");
    git(dir.path(), &["push", "--quiet", "mirror", "refs/heads/main:refs/heads/main"]);
    backend.refresh(dir.path()).unwrap();
    let err = backend.git_fetch(dir.path(), None).unwrap_err();
    assert!(err.to_string().contains("no git remotes to fetch from"), "{err}");

    // The `git.fetch` setting picks the defaults instead.
    write_repo_config(
        dir.path(),
        "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
         git.fetch = [\"mirror\"]\n",
    );
    let mirror_main = bare_branch(bare_mirror.path(), "main").unwrap();
    bare_commit(bare_mirror.path(), "main", &mirror_main, "mirror: one");
    let outcome = backend.git_fetch(dir.path(), None).unwrap();
    assert!(outcome.operation_id.is_some());
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "fetch from git remote(s) mirror"
    );

    // An explicit multi-remote fetch runs as one operation, with the
    // remotes named in listing order — not request order (pinned
    // against the CLI, which does the same).
    let up = bare_branch(bare_upstream.path(), "main").unwrap();
    bare_commit(bare_upstream.path(), "main", &up, "upstream: two");
    let mi = bare_branch(bare_mirror.path(), "main").unwrap();
    bare_commit(bare_mirror.path(), "main", &mi, "mirror: two");
    let outcome = backend
        .git_fetch(dir.path(), Some(&["upstream".into(), "mirror".into()]))
        .unwrap();
    assert_eq!(outcome.summary, "Fetched 2 bookmark updates from mirror and upstream");
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "fetch from git remote(s) mirror, upstream"
    );

    // An explicitly-named unknown remote refuses (curated deviation —
    // the CLI warns and continues), recording nothing.
    let err = backend
        .git_fetch(dir.path(), Some(&["upstream".into(), "nosuch".into()]))
        .unwrap_err();
    assert!(err.to_string().contains("no git remote named"), "{err}");
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations[0].id, snapshot.operations[0].id, "refusal recorded nothing");
}

/// Writes a commit into a bare repo and publishes it as a PR head ref
/// (`refs/pull/<N>/head`) with no `refs/heads/*` counterpart — exactly
/// how GitHub serves a cross-fork PR on the base repository.
fn bare_pull_ref(bare: &Path, number: u64, parent: &str, message: &str) -> String {
    let tree = git(bare, &["hash-object", "-t", "tree", "-w", "/dev/null"]);
    let commit = git(
        bare,
        &[
            "-c",
            "user.name=Contributor",
            "-c",
            "user.email=contributor@example.com",
            "commit-tree",
            &tree,
            "-p",
            parent,
            "-m",
            message,
        ],
    );
    git(
        bare,
        &["update-ref", &format!("refs/pull/{number}/head"), &commit],
    );
    commit
}

#[test]
fn fetch_pr_head_creates_a_review_bookmark() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    build_colocated_repo(dir.path(), &backend);
    add_bare_origin(dir.path(), bare.path());
    backend
        .push_bookmarks(dir.path(), &["main".into()], None)
        .unwrap();

    // The "PR": a contributor's commit the base repo serves only
    // through refs/pull/7/head — jj alone cannot fetch it
    // (jj-vcs/jj#4388), which is the whole point of this method.
    let main_commit = bare_branch(bare.path(), "main").unwrap();
    let pr_commit = bare_pull_ref(bare.path(), 7, &main_commit, "contributor: fix the thing");

    let outcome = backend
        .fetch_pr_head(dir.path(), "origin", 7, "pr/7")
        .unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, "Fetched PR #7 into pr/7");
    let target = outcome.target_change.expect("selection follows the PR head");

    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(
        snapshot.operations[0].description,
        "fetch pull request #7 into bookmark pr/7"
    );
    let bookmark = snapshot
        .bookmarks
        .iter()
        .find(|b| b.name == "pr/7")
        .expect("review bookmark exists");
    assert!(bookmark.is_local);
    assert_eq!(bookmark.sync, SyncState::LocalOnly, "tracks nothing remote");
    assert_eq!(bookmark.target, target);
    let node = snapshot
        .nodes
        .iter()
        .find(|n| n.id == target)
        .expect("the PR head is drawn");
    assert_eq!(node.description, "contributor: fix the thing");
    assert!(pr_commit.starts_with(&node.commit_id));

    // A taken bookmark name refuses before anything runs.
    let err = backend
        .fetch_pr_head(dir.path(), "origin", 7, "pr/7")
        .unwrap_err();
    assert!(err.to_string().contains("already exists"), "{err}");

    // An unknown remote is a stale plan, refused like git_fetch's.
    let err = backend
        .fetch_pr_head(dir.path(), "nosuch", 7, "pr/7-again")
        .unwrap_err();
    assert!(err.to_string().contains("no git remote named"), "{err}");

    // A PR the remote does not serve gets a plain story, and the
    // refusal records nothing.
    let before = backend.open(dir.path()).unwrap();
    let err = backend
        .fetch_pr_head(dir.path(), "origin", 99, "pr/99")
        .unwrap_err();
    assert!(err.to_string().contains("no pull request #99"), "{err}");
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations[0].id, before.operations[0].id);
}

#[test]
fn trunk_text_file_reads_docs_from_the_trunk_tree() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    build_colocated_repo(dir.path(), &backend);

    // Put a PR template (and a root-level decoy) on the change trunk
    // points at: write the files, snapshot them into the working copy,
    // and move main there.
    std::fs::create_dir_all(dir.path().join(".github")).unwrap();
    std::fs::write(
        dir.path().join(".github/PULL_REQUEST_TEMPLATE.md"),
        "## Checklist\n- [ ] tests\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("PULL_REQUEST_TEMPLATE.md"), "root decoy\n").unwrap();
    let wc = backend.refresh(dir.path()).unwrap().working_copy;
    backend
        .move_bookmark(dir.path(), "main", &wc)
        .unwrap();

    // The first candidate that exists wins — candidate order is the
    // caller's precedence.
    let found = backend
        .trunk_text_file(
            dir.path(),
            &[
                ".github/PULL_REQUEST_TEMPLATE.md".to_owned(),
                "PULL_REQUEST_TEMPLATE.md".to_owned(),
            ],
        )
        .unwrap()
        .expect("template found on trunk");
    assert_eq!(found.0, ".github/PULL_REQUEST_TEMPLATE.md");
    assert_eq!(found.1, "## Checklist\n- [ ] tests\n");

    // Missing candidates skip to the next; all-missing answers None.
    let found = backend
        .trunk_text_file(
            dir.path(),
            &[
                "docs/PULL_REQUEST_TEMPLATE.md".to_owned(),
                "PULL_REQUEST_TEMPLATE.md".to_owned(),
            ],
        )
        .unwrap()
        .expect("the root file answers when .github is not asked for");
    assert_eq!(found.0, "PULL_REQUEST_TEMPLATE.md");
    assert_eq!(
        backend
            .trunk_text_file(dir.path(), &["nope.md".to_owned()])
            .unwrap(),
        None
    );
}

/// Records one described change on top of `parent` that writes
/// `files`, and answers its node id and commit id. The working copy
/// ends up on a fresh change above it.
fn record_change(
    root: &Path,
    backend: &JjBackend,
    parent: &str,
    description: &str,
    files: &[(&str, &str)],
) -> (String, String) {
    backend.new_change(root, parent).unwrap();
    for (name, text) in files {
        std::fs::write(root.join(name), text).unwrap();
    }
    let id = backend.refresh(root).unwrap().working_copy;
    backend.describe(root, &id, description).unwrap();
    backend.new_change(root, &id).unwrap();
    let snapshot = backend.open(root).unwrap();
    let commit = snapshot.nodes.iter().find(|n| n.id == id).unwrap().commit_id.clone();
    (id, commit)
}

#[test]
fn landed_check_asks_whether_a_trunk_commit_holds_the_changes() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);

    // A stack of two on trunk: `a` rewrites file.txt's only line and
    // adds a.txt, `b` rewrites the same line again and adds b.txt.
    let (a, a_commit) =
        record_change(root, &backend, &first, "a", &[("file.txt", "two\n"), ("a.txt", "a\n")]);
    let (b, b_commit) =
        record_change(root, &backend, &a, "b", &[("file.txt", "three\n"), ("b.txt", "b\n")]);

    // Nothing has landed: a commit that is not on trunk is elsewhere,
    // one this repository has never seen is unfetched.
    assert_eq!(
        backend.landed_check(root, "origin", "main", &a_commit, &a_commit, &a, &a).unwrap(),
        LandedCheck::Elsewhere
    );
    assert_eq!(
        backend
            .landed_check(root, "origin", "main", "0123456789abcdef0123456789abcdef01234567", &a_commit, &a, &a)
            .unwrap(),
        LandedCheck::Unfetched
    );

    // Trunk gains someone else's commit, then a commit that carries
    // only half of `a`: the line, without a.txt. The loss is named.
    let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
    let (lossy, lossy_commit) =
        record_change(root, &backend, &other, "a (#1)", &[("file.txt", "two\n")]);
    backend.move_bookmark(root, "main", &lossy).unwrap();
    assert_eq!(
        backend.landed_check(root, "origin", "main", &lossy_commit, &a_commit, &a, &a).unwrap(),
        LandedCheck::Missing { paths: vec!["a.txt".to_owned()], more: 0 }
    );

    // A squash of all of `a`, as GitHub makes one: a new commit with
    // `a`'s content on a trunk that moved underneath it. It holds `a`
    // and does not hold `b`: both of b's paths would still change.
    let (squash, squash_commit) =
        record_change(root, &backend, &lossy, "a (#2)", &[("a.txt", "a\n")]);
    backend.move_bookmark(root, "main", &squash).unwrap();
    assert_eq!(
        backend.landed_check(root, "origin", "main", &squash_commit, &a_commit, &a, &a).unwrap(),
        LandedCheck::Landed
    );
    let b_missing = LandedCheck::Missing {
        paths: vec!["b.txt".to_owned(), "file.txt".to_owned()],
        more: 0,
    };
    assert_eq!(
        backend.landed_check(root, "origin", "main", &squash_commit, &b_commit, &b, &b).unwrap(),
        b_missing
    );
    // The run `a..=b` as one question: `a` is there, `b` is not.
    assert_eq!(
        backend.landed_check(root, "origin", "main", &squash_commit, &b_commit, &a, &b).unwrap(),
        b_missing
    );

    // A later trunk commit that rewrites the same line does not turn
    // the landing into a missing one: the question is about the
    // landing commit, not about trunk's tip.
    let (later, _) =
        record_change(root, &backend, &squash, "later", &[("file.txt", "rewritten\n")]);
    backend.move_bookmark(root, "main", &later).unwrap();
    assert_eq!(
        backend.landed_check(root, "origin", "main", &squash_commit, &a_commit, &a, &a).unwrap(),
        LandedCheck::Landed
    );
    // Asked about the earlier, lossy commit: it does not hold `a`,
    // and trunk's tip no longer does either (the line was rewritten),
    // so the loss stands.
    assert_eq!(
        backend.landed_check(root, "origin", "main", &lossy_commit, &a_commit, &a, &a).unwrap(),
        LandedCheck::Missing { paths: vec!["a.txt".to_owned()], more: 0 }
    );
}

#[test]
fn landed_check_finds_changes_that_reached_trunk_another_way() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    // `b` sits on `a`. Its pull request merged into a's branch, as the
    // commit `into_a` (never on trunk); then a's branch landed whole,
    // as one squash holding both.
    let (a, _) = record_change(root, &backend, &first, "a", &[("a.txt", "a\n")]);
    let (b, b_commit) = record_change(root, &backend, &a, "b", &[("b.txt", "b\n")]);
    let (_, into_a) = record_change(root, &backend, &a, "b (#2)", &[("b.txt", "b\n")]);

    // Before anything landed, b's merge is elsewhere and that is all.
    assert_eq!(
        backend.landed_check(root, "origin", "main", &into_a, &b_commit, &b, &b).unwrap(),
        LandedCheck::Elsewhere
    );

    let (squash, _) = record_change(
        root,
        &backend,
        &first,
        "a (#1)",
        &[("a.txt", "a\n"), ("b.txt", "b\n")],
    );
    backend.move_bookmark(root, "main", &squash).unwrap();
    // The commit GitHub names for b's merge is still not on trunk, but
    // trunk holds b's changes: they arrived inside a's squash.
    assert_eq!(
        backend.landed_check(root, "origin", "main", &into_a, &b_commit, &b, &b).unwrap(),
        LandedCheck::Held
    );
}

/// A segment whose bottom change is a merge: the branch it merges in
/// is part of what its pull request carries, so the diff is measured
/// from the commit below it in the stack (its first parent), never
/// from all its parents merged.
#[test]
fn landed_check_measures_a_merge_from_the_commit_below_it() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    // `topic` merges a side branch (which adds side.txt) into a branch
    // at trunk. Its pull request was "merged" at its own head, into
    // some integration branch: never on trunk.
    let (topic, landing) = {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let base = resolve_change_commit(&repo, &first).unwrap();
        let store = repo.store().clone();
        let with_side = file_tree(&store, &[("file.txt", "one\n"), ("side.txt", "side\n")]);
        let mut tx = repo.start_transaction();
        let side =
            write_commit_with_tree(&mut tx, vec![base.id().clone()], "side", with_side.clone());
        let topic = write_commit_with_tree(
            &mut tx,
            vec![base.id().clone(), side.id().clone()],
            "topic: merge side",
            with_side.clone(),
        );
        // The same content landed properly, as a squash on trunk,
        // kept aside until the bookmark moves to it.
        let landing = write_commit_with_tree(
            &mut tx,
            vec![base.id().clone()],
            "topic (#1)",
            with_side,
        );
        pollster::block_on(tx.commit("a merge and its squash")).unwrap();
        (topic.id().hex(), landing.id().hex())
    };

    // Trunk has no side.txt, and the pull request's merge is off
    // trunk: the changes have not landed.
    assert_eq!(
        backend.landed_check(root, "origin", "main", &topic, &topic, &topic, &topic).unwrap(),
        LandedCheck::Elsewhere
    );
    // Asked about a trunk commit that lacks the file, the loss is named.
    let first_commit = {
        let snapshot = backend.open(root).unwrap();
        snapshot.nodes.iter().find(|n| n.id == first).unwrap().commit_id.clone()
    };
    assert_eq!(
        backend.landed_check(root, "origin", "main", &first_commit, &topic, &topic, &topic).unwrap(),
        LandedCheck::Missing { paths: vec!["side.txt".to_owned()], more: 0 }
    );
    // Once the squash is trunk, it holds the merge's content.
    backend.move_bookmark(root, "main", &landing).unwrap();
    assert_eq!(
        backend.landed_check(root, "origin", "main", &landing, &topic, &topic, &topic).unwrap(),
        LandedCheck::Landed
    );
}

/// A branch name can outlive its pull request. The earlier pull
/// request's merge vouches for the commits it was merged from and for
/// nothing else: new work under the same name is judged by trunk's
/// tip, even when the old merge happens to contain the same patch
/// (it was reverted since).
#[test]
fn landed_check_asks_trunks_tip_when_the_pull_request_had_another_head() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    // The flag goes on in a pull request that lands as a squash, and
    // is turned off again on trunk.
    let (old, old_commit) =
        record_change(root, &backend, &first, "flag on", &[("file.txt", "on\n")]);
    let (squash, squash_commit) =
        record_change(root, &backend, &first, "flag on (#1)", &[("file.txt", "on\n")]);
    let (revert, _) =
        record_change(root, &backend, &squash, "revert", &[("file.txt", "one\n")]);
    backend.move_bookmark(root, "main", &revert).unwrap();
    // The pull request's own change did land, revert or no revert.
    assert_eq!(
        backend.landed_check(root, "origin", "main", &squash_commit, &old_commit, &old, &old).unwrap(),
        LandedCheck::Landed
    );

    // A fresh change turns the flag on again, under the old branch
    // name. The old merge holds the very same patch, and it says
    // nothing about this change: trunk's tip has the flag off.
    let (again, again_commit) =
        record_change(root, &backend, &revert, "flag on again", &[("file.txt", "on\n")]);
    assert_eq!(
        backend.landed_check(root, "origin", "main", &squash_commit, &old_commit, &again, &again).unwrap(),
        LandedCheck::Missing { paths: vec!["file.txt".to_owned()], more: 0 }
    );
    // The same holds when the forge names a head this repository has
    // never seen.
    assert_eq!(
        backend
            .landed_check(
                root, "origin", "main",
                &squash_commit,
                "0123456789abcdef0123456789abcdef01234567",
                &again,
                &again,
            )
            .unwrap(),
        LandedCheck::Missing { paths: vec!["file.txt".to_owned()], more: 0 }
    );
    // When trunk's tip does hold it, a pull request with another head
    // is no obstacle: a change reworded after it merged still counts.
    let (relanded, _) =
        record_change(root, &backend, &revert, "flag on again (#2)", &[("file.txt", "on\n")]);
    backend.move_bookmark(root, "main", &relanded).unwrap();
    assert_eq!(
        backend.landed_check(root, "origin", "main", &squash_commit, &old_commit, &again, &again).unwrap(),
        LandedCheck::Held
    );
    let _ = again_commit;
}

/// Commits that are part of trunk's history are judged where they
/// entered it. A merge commit that kept their content landed them,
/// whatever commit the forge names; a merge that took the branch in
/// and kept none of its content did not (GitHub marks that pull
/// request merged all the same, and names the merge).
#[test]
fn landed_check_asks_the_commit_where_a_branch_entered_trunk() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (topic, topic_commit) =
        record_change(root, &backend, &first, "topic", &[("topic.txt", "t\n")]);
    let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
    // Two merges of the topic into trunk's line: one keeps its file,
    // one keeps trunk's content only (`git merge -s ours`).
    let merge_of = |files: &[(&str, &str)], description: &str| {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let line = resolve_change_commit(&repo, &other).unwrap();
        let head = resolve_change_commit(&repo, &topic).unwrap();
        let store = repo.store().clone();
        let tree = file_tree(&store, files);
        let mut tx = repo.start_transaction();
        let merge = write_commit_with_tree(
            &mut tx,
            vec![line.id().clone(), head.id().clone()],
            description,
            tree,
        );
        pollster::block_on(tx.commit("a merge commit")).unwrap();
        merge.id().hex()
    };
    let kept = merge_of(
        &[("file.txt", "one\n"), ("other.txt", "o\n"), ("topic.txt", "t\n")],
        "Merge pull request #1",
    );
    let dropped = merge_of(
        &[("file.txt", "one\n"), ("other.txt", "o\n")],
        "Merge topic, keeping ours",
    );
    let unknown = "0123456789abcdef0123456789abcdef01234567";
    let check = |landing: &str| {
        backend
            .landed_check(root, "origin", "main", landing, &topic_commit, &topic_commit, &topic_commit)
            .unwrap()
    };
    // Not on trunk yet.
    assert_eq!(check(&kept), LandedCheck::Elsewhere);

    // The merge that kept the file: landed, also when the commit the
    // forge names has not been seen here, and also when it names the
    // pull request's own head.
    backend.move_bookmark(root, "main", &kept).unwrap();
    for landing in [kept.as_str(), unknown, topic_commit.as_str()] {
        assert_eq!(check(landing), LandedCheck::Landed, "{landing}");
    }
    // A later commit on trunk that removes the file again does not
    // undo that: the question is about the merge.
    backend.new_change(root, &kept).unwrap();
    std::fs::remove_file(root.join("topic.txt")).unwrap();
    let removal = backend.refresh(root).unwrap().working_copy;
    backend.describe(root, &removal, "remove topic.txt again").unwrap();
    backend.new_change(root, &removal).unwrap();
    backend.move_bookmark(root, "main", &removal).unwrap();
    assert_eq!(check(&kept), LandedCheck::Landed);

    // The merge that dropped it: the commits are in trunk's history
    // and the file is not on trunk. Whatever the forge names.
    backend.move_bookmark(root, "main", &dropped).unwrap();
    for landing in [dropped.as_str(), unknown, topic_commit.as_str()] {
        assert_eq!(
            check(landing),
            LandedCheck::Missing { paths: vec!["topic.txt".to_owned()], more: 0 },
            "{landing}"
        );
    }
    // Trunk moved straight onto the branch (a push of trunk to the
    // topic): the commit entered trunk as itself.
    backend.move_bookmark(root, "main", &topic).unwrap();
    assert_eq!(check(&topic_commit), LandedCheck::Landed);
}

/// After a landing the rest of a stack is rebuilt on trunk as the
/// remote has it after the fetch. The local bookmark of the same name
/// can be ahead of it with commits nobody pushed, and is the one the
/// snapshot marks as trunk.
#[test]
fn rebase_onto_trunk_follows_the_remote_past_an_unpushed_local_bookmark() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    write_repo_config(
        root,
        "user.name = \"Test User\"\nuser.email = \"test@example.com\"\n\
         [revset-aliases]\n'trunk()' = 'main@origin'\n",
    );
    add_bare_origin(root, bare.path());
    backend.push_bookmarks(root, &["main".into()], None).unwrap();

    // A change waiting to land, and work committed on the local main
    // that was never pushed.
    let (topic, _) = record_change(root, &backend, &first, "topic", &[("topic.txt", "t\n")]);
    let (unpushed, _) =
        record_change(root, &backend, &first, "unpushed", &[("local.txt", "l\n")]);
    backend.move_bookmark(root, "main", &unpushed).unwrap();
    // The remote's main moves on, and a fetch brings it.
    let remote_first = bare_branch(bare.path(), "main").unwrap();
    let landed = bare_commit(bare.path(), "main", &remote_first, "landed on the remote");
    backend.git_fetch(root, None).unwrap();

    let snapshot = backend.open(root).unwrap();
    let marked = snapshot.bookmarks.iter().find(|b| b.is_trunk).unwrap();
    assert!(marked.is_local, "the local main is the bookmark marked as trunk");
    assert_eq!(marked.target, unpushed, "and it still sits on the unpushed commit");

    backend.rebase_onto_trunk(root, "origin", "main", &topic, &[]).unwrap();
    let snapshot = backend.open(root).unwrap();
    let moved = snapshot.nodes.iter().find(|n| n.id == topic).unwrap();
    let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
    assert_eq!(parent.description, "landed on the remote");
    assert!(landed.starts_with(&parent.commit_id));
    // Already there: nothing more is recorded.
    assert!(backend
        .rebase_onto_trunk(root, "origin", "main", &topic, &[])
        .unwrap()
        .operation_id
        .is_none());
}

/// With no `trunk()` of the user's own, Jiji's default takes the
/// latest of the remote's main and the local one. A commit made on
/// the local main after the last fetch is then `trunk()`, and it is
/// not what a pull request lands on. Landing goes by the remote's
/// branch: for the check and for the rebase.
#[test]
fn landing_goes_by_the_remotes_trunk_when_the_default_trunk_is_a_local_commit() {
    let dir = tempfile::tempdir().unwrap();
    let bare = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    add_bare_origin(root, bare.path());
    backend.push_bookmarks(root, &["main".into()], None).unwrap();
    let (lower, lower_commit) =
        record_change(root, &backend, &first, "lower", &[("lower.txt", "l\n")]);
    let (upper, _) = record_change(root, &backend, &lower, "upper", &[("upper.txt", "u\n")]);

    // The lower change's pull request is squashed on the remote, and
    // a fetch brings the squash; the local main follows it.
    let squash = {
        // `lower` sits directly on trunk, so its tree is the squash's.
        // The bare repository needs that tree before it can commit it.
        let lower_tree = git(root, &["rev-parse", &format!("{lower_commit}^{{tree}}")]);
        // Keep the transfer out of refs/heads. A push by URL can also
        // create a tracking branch, which the next fetch would prune.
        let scratch = format!("{lower_commit}:refs/jiji-test/scratch-lower");
        git(root, &["push", "--quiet", bare.path().to_str().unwrap(), &scratch]);
        let parent = bare_branch(bare.path(), "main").unwrap();
        let commit = git(
            bare.path(),
            &[
                "-c",
                "user.name=Upstream",
                "-c",
                "user.email=upstream@example.com",
                "commit-tree",
                &lower_tree,
                "-p",
                &parent,
                "-m",
                "lower (#1)",
            ],
        );
        git(bare.path(), &["update-ref", "refs/heads/main", &commit]);
        git(
            bare.path(),
            &["update-ref", "-d", "refs/jiji-test/scratch-lower"],
        );
        commit
    };
    backend.git_fetch(root, None).unwrap();
    // Then a commit on the local main, not pushed. It is newer than
    // the squash, so the default `trunk()` now names it.
    let squash_node = {
        let snapshot = backend.open(root).unwrap();
        snapshot.nodes.iter().find(|n| squash.starts_with(&n.commit_id)).unwrap().id.clone()
    };
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let (unpushed, _) = record_change(
        root,
        &backend,
        &squash_node,
        "unpushed",
        &[("unpublished.txt", "x\n")],
    );
    backend.move_bookmark(root, "main", &unpushed).unwrap();
    let snapshot = backend.open(root).unwrap();
    let unpushed_node = snapshot.nodes.iter().find(|n| n.id == unpushed).unwrap();
    assert_eq!(
        unpushed_node.kind,
        NodeKind::Immutable,
        "the default trunk() has moved onto the unpushed commit"
    );

    // The check judges the squash against the remote's main.
    assert_eq!(
        backend
            .landed_check(root, "origin", "main", &squash, &lower_commit, &lower, &lower)
            .unwrap(),
        LandedCheck::Landed
    );
    // And the rest of the stack goes onto the squash, not onto the
    // unpushed commit.
    backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    let snapshot = backend.open(root).unwrap();
    let moved = snapshot.nodes.iter().find(|n| n.id == upper).unwrap();
    let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
    assert!(squash.starts_with(&parent.commit_id), "{}", parent.description);
    // Its tree has nothing of the unpushed commit.
    let tree = git(root, &["ls-tree", "-r", "--name-only", &resolved_commit_id(root, &upper)]);
    assert!(tree.contains("upper.txt") && tree.contains("lower.txt"), "{tree}");
    assert!(!tree.contains("unpublished.txt"), "{tree}");

    // A fetch can also change which branch `trunk()` names. The
    // default alias takes the latest of `main`, `master` and `trunk`:
    // someone moves `master` ahead of `main` on the remote.
    std::thread::sleep(std::time::Duration::from_millis(1100));
    let squash_tree = git(bare.path(), &["rev-parse", &format!("{squash}^{{tree}}")]);
    let legacy = git(
        bare.path(),
        &[
            "-c",
            "user.name=Upstream",
            "-c",
            "user.email=upstream@example.com",
            "commit-tree",
            &squash_tree,
            "-p",
            &squash,
            "-m",
            "legacy",
        ],
    );
    git(bare.path(), &["update-ref", "refs/heads/master", &legacy]);
    backend.git_fetch(root, None).unwrap();
    assert_eq!(
        backend.open(root).unwrap().trunk_bookmark,
        "master",
        "trunk() names the other branch now"
    );
    // A landing that was planned for `main` stays on `main`: the
    // stack is where it should be, and is not moved onto `master`.
    backend.rebase_onto_trunk(root, "origin", "main", &upper, &[]).unwrap();
    let snapshot = backend.open(root).unwrap();
    let moved = snapshot.nodes.iter().find(|n| n.id == upper).unwrap();
    let parent = snapshot.nodes.iter().find(|n| n.id == moved.parents[0]).unwrap();
    assert!(squash.starts_with(&parent.commit_id), "{}", parent.description);

    // And a branch the remote does not have is refused, not replaced
    // by a local bookmark of that name.
    backend.create_bookmark(root, "develop", &upper).unwrap();
    let err = backend
        .landed_check(root, "origin", "develop", &squash, &lower_commit, &lower, &lower)
        .unwrap_err();
    assert!(err.to_string().contains("from origin here to land on"), "{err}");
    let err = backend
        .rebase_onto_trunk(root, "origin", "develop", &upper, &[])
        .unwrap_err();
    assert!(err.to_string().contains("from origin here to land on"), "{err}");
}

/// A change that merges a side branch in keeps that branch when the
/// stack moves onto trunk. Only the parent that landed is replaced:
/// with the destination as its one parent, the change would lose
/// everything the side branch brings.
#[test]
fn rebase_onto_trunk_keeps_the_other_parent_of_a_merge() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    // `lower` lands as a squash. `upper` sits on it and merges `side`.
    let (lower, lower_commit) =
        record_change(root, &backend, &first, "lower", &[("lower.txt", "l\n")]);
    let (side, _) = record_change(root, &backend, &first, "side", &[("side.txt", "s\n")]);
    let upper = {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let below = resolve_change_commit(&repo, &lower).unwrap();
        let other = resolve_change_commit(&repo, &side).unwrap();
        let store = repo.store().clone();
        let tree = file_tree(
            &store,
            &[("file.txt", "one\n"), ("lower.txt", "l\n"), ("side.txt", "s\n"), ("upper.txt", "u\n")],
        );
        let mut tx = repo.start_transaction();
        let upper = write_commit_with_tree(
            &mut tx,
            vec![below.id().clone(), other.id().clone()],
            "upper: merge side",
            tree,
        );
        pollster::block_on(tx.commit("a merge on the stack")).unwrap();
        upper.id().hex()
    };
    let (squash, _) =
        record_change(root, &backend, &first, "lower (#1)", &[("lower.txt", "l\n")]);
    backend.move_bookmark(root, "main", &squash).unwrap();

    let files_of = |commit: &str| {
        let mut files: Vec<String> = git(root, &["ls-tree", "-r", "--name-only", commit])
            .lines()
            .map(str::to_owned)
            .collect();
        files.sort();
        files
    };
    // What landing the original tip would put on trunk.
    let expected = vec!["file.txt", "lower.txt", "side.txt", "upper.txt"];
    assert_eq!(files_of(&upper), expected);

    let outcome = backend
        .rebase_onto_trunk(root, "origin", "main", &upper, std::slice::from_ref(&lower_commit))
        .unwrap();
    let moved = outcome.target_change.unwrap();
    let snapshot = backend.open(root).unwrap();
    let node = snapshot.nodes.iter().find(|n| n.id == moved).unwrap();
    assert_eq!(node.parents, vec![squash.clone(), side.clone()], "trunk, and the side branch");
    let rebased = resolved_commit_id(root, &moved);
    assert_eq!(files_of(&rebased), expected);
    // Trunk is the squash of what was under the tip and nothing else,
    // so the rebased change has the very tree the tip had: landing it
    // leaves trunk as landing the tip would have.
    let tree_of = |commit: &str| git(root, &["rev-parse", &format!("{commit}^{{tree}}")]);
    assert_eq!(tree_of(&rebased), tree_of(&upper));

    // A change none of whose parents landed is left where it is.
    let (loose, _) = record_change(root, &backend, &side, "loose", &[("loose.txt", "x\n")]);
    let outcome = backend
        .rebase_onto_trunk(root, "origin", "main", &loose, std::slice::from_ref(&lower_commit))
        .unwrap();
    assert!(outcome.operation_id.is_none());
    assert!(outcome.summary.contains("left where it is"), "{}", outcome.summary);
}

/// "Update branch" on GitHub adds a merge of trunk to a pull request's
/// branch, and the pull request is then merged there. A Land planned
/// from the commit that was here checks that commit, sweeps it, and
/// leaves the bookmark, which the fetch moved onto GitHub's merge. A
/// second Land plans from what is left and finishes: this pins the
/// two answers that makes true.
#[test]
fn a_branch_updated_on_github_before_its_merge_is_cleaned_up_in_two_lands() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (topic, topic_commit) =
        record_change(root, &backend, &first, "topic", &[("topic.txt", "t\n")]);
    backend.create_bookmark(root, "topic", &topic).unwrap();
    let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
    backend.move_bookmark(root, "main", &other).unwrap();
    // GitHub's "Update branch": a merge of main into the topic.
    let updated = {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let head = resolve_change_commit(&repo, &topic).unwrap();
        let trunk = resolve_change_commit(&repo, &other).unwrap();
        let store = repo.store().clone();
        let tree = file_tree(
            &store,
            &[("file.txt", "one\n"), ("other.txt", "o\n"), ("topic.txt", "t\n")],
        );
        let mut tx = repo.start_transaction();
        let merge = write_commit_with_tree(
            &mut tx,
            vec![head.id().clone(), trunk.id().clone()],
            "Merge branch 'main' into topic",
            tree,
        );
        pollster::block_on(tx.commit("update branch")).unwrap();
        merge.id().hex()
    };
    // GitHub squashes that head onto main, and the fetch moves the
    // bookmark to it.
    let (squash, squash_commit) =
        record_change(root, &backend, &other, "topic (#1)", &[("topic.txt", "t\n")]);
    backend.move_bookmark(root, "main", &squash).unwrap();
    backend.move_bookmark(root, "topic", &updated).unwrap();

    // First Land: planned from the topic's own commit. The pull
    // request had another head, so trunk's tip vouches for it.
    assert_eq!(
        backend
            .landed_check(root, "origin", "main", &squash_commit, &updated, &topic_commit, &topic_commit)
            .unwrap(),
        LandedCheck::Held
    );
    // The bookmark is no longer there, so it stays; the checked
    // commit is abandoned, which rewrites the merge above it.
    assert!(backend.delete_bookmark_at(root, "topic", &topic_commit).is_err());
    backend.abandon_changes(root, &[topic_commit]).unwrap();

    // Second Land: the stack under "topic" is what is left of the
    // merge, and trunk holds all of it.
    let snapshot = backend.open(root).unwrap();
    let bookmark = snapshot.bookmarks.iter().find(|b| b.name == "topic").unwrap();
    let left = snapshot.nodes.iter().find(|n| n.id == bookmark.target).unwrap();
    assert_eq!(left.kind, NodeKind::Mutable);
    let left_commit = left.commit_id.clone();
    assert_eq!(
        backend
            .landed_check(root, "origin", "main", &squash_commit, &updated, &left_commit, &left_commit)
            .unwrap(),
        LandedCheck::Held
    );
    backend.delete_bookmark_at(root, "topic", &left_commit).unwrap();
    backend.abandon_changes(root, &[left_commit]).unwrap();
    let snapshot = backend.open(root).unwrap();
    assert!(!snapshot.bookmarks.iter().any(|b| b.name == "topic"));
    assert!(
        snapshot
            .nodes
            .iter()
            .all(|n| n.kind != NodeKind::Mutable || n.description.is_empty()),
        "nothing of the topic is left"
    );
}

/// A pull request of two commits, taken into trunk by a merge that
/// keeps the second commit's file and drops the first one's change. A
/// caller that has only the pull request's head (a landed bookmark
/// found again, with nothing mutable left to walk) names that one
/// commit as the whole span. The merge is asked about everything it
/// brought in all the same.
#[test]
fn landed_check_asks_a_merge_about_the_whole_branch_it_brought_in() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (flag, _) = record_change(root, &backend, &first, "topic: flag on", &[("flag.txt", "on\n")]);
    let (topic, head) = record_change(root, &backend, &flag, "topic: a file", &[("new.txt", "n\n")]);
    let (other, _) = record_change(root, &backend, &first, "other", &[("other.txt", "o\n")]);
    let merge_of = |files: &[(&str, &str)], description: &str| {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let line = resolve_change_commit(&repo, &other).unwrap();
        let branch = resolve_change_commit(&repo, &topic).unwrap();
        let store = repo.store().clone();
        let tree = file_tree(&store, files);
        let mut tx = repo.start_transaction();
        let merge = write_commit_with_tree(
            &mut tx,
            vec![line.id().clone(), branch.id().clone()],
            description,
            tree,
        );
        pollster::block_on(tx.commit("a merge commit")).unwrap();
        merge.id().hex()
    };
    let partial = merge_of(
        &[("file.txt", "one\n"), ("new.txt", "n\n"), ("other.txt", "o\n")],
        "Merge topic, without its flag",
    );
    let whole = merge_of(
        &[("file.txt", "one\n"), ("flag.txt", "on\n"), ("new.txt", "n\n"), ("other.txt", "o\n")],
        "Merge pull request #1",
    );
    // Head, head, head: all a caller without the commits can say.
    let by_head = |landing: &str| {
        backend.landed_check(root, "origin", "main", landing, &head, &head, &head).unwrap()
    };
    backend.move_bookmark(root, "main", &partial).unwrap();
    assert_eq!(
        by_head(&partial),
        LandedCheck::Missing { paths: vec!["flag.txt".to_owned()], more: 0 }
    );
    backend.move_bookmark(root, "main", &whole).unwrap();
    assert_eq!(by_head(&whole), LandedCheck::Landed);
}

/// Seen on GitHub. A flag is off. The lower pull request turns it on,
/// the upper one turns it off again, and trunk turns it on by itself.
/// The tip, merged in one go, leaves trunk's "on" alone: the stack as
/// a whole does not touch the flag. One pull request at a time, the
/// lower one merges cleanly (trunk already has its change) and the
/// upper one then turns the flag off. Both ways are computed and
/// compared before anything merges.
#[test]
fn landing_one_at_a_time_is_compared_with_landing_the_tip() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (base, _) = record_change(root, &backend, &first, "flag off", &[("flag.txt", "off\n")]);
    backend.move_bookmark(root, "main", &base).unwrap();
    let (lower, lower_commit) = record_change(
        root,
        &backend,
        &base,
        "lower: flag on",
        &[("flag.txt", "on\n"), ("lower.txt", "l\n")],
    );
    let (_, upper_commit) = record_change(
        root,
        &backend,
        &lower,
        "upper: flag off again",
        &[("flag.txt", "off\n"), ("upper.txt", "u\n")],
    );
    let (flag_on, _) =
        record_change(root, &backend, &base, "someone turns the flag on", &[("flag.txt", "on\n")]);
    let (elsewhere, _) =
        record_change(root, &backend, &base, "someone adds a file", &[("other.txt", "o\n")]);
    let two_pull_requests = || {
        backend
            .lands_as_tip(root, "origin", "main", &lower_commit, &lower_commit, &upper_commit)
            .unwrap()
    };

    // Trunk where the stack was based: nothing to compare.
    assert_eq!(two_pull_requests(), TipCheck::Same);
    // Trunk moved somewhere the stack does not go: both ways agree.
    backend.move_bookmark(root, "main", &elsewhere).unwrap();
    assert_eq!(two_pull_requests(), TipCheck::Same);
    // Trunk made the lower pull request's change itself.
    backend.move_bookmark(root, "main", &flag_on).unwrap();
    assert_eq!(
        two_pull_requests(),
        TipCheck::Differs { paths: vec!["flag.txt".to_owned()], more: 0 }
    );
    // The same two commits as one pull request are the tip, merged in
    // one piece: there is nothing to differ from.
    assert_eq!(
        backend
            .lands_as_tip(root, "origin", "main", &lower_commit, &upper_commit, &upper_commit)
            .unwrap(),
        TipCheck::Same
    );
    // A stack that does not sit on trunk's history is not judged.
    assert_eq!(
        backend
            .lands_as_tip(root, "origin", "main", &upper_commit, &upper_commit, &upper_commit)
            .unwrap(),
        TipCheck::Unknown
    );
}

/// The same comparison once the bottom of a stack has landed, which
/// is when what is left gets rebased onto trunk one change at a time.
/// A squash leaves the landed commits here, off trunk's history, with
/// the rest of the stack on them: that base counts when trunk holds
/// its content. (Seen on GitHub: the lower pull request merged, trunk
/// turned a flag on by itself, the middle one turns it on and the
/// upper one off again. Resumed, the stack landed with the flag off.)
#[test]
fn the_rest_of_a_stack_is_compared_with_its_tip_once_what_is_below_has_landed() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (base, _) = record_change(root, &backend, &first, "flag off", &[("flag.txt", "off\n")]);
    backend.move_bookmark(root, "main", &base).unwrap();
    let (lower, _) = record_change(root, &backend, &base, "lower", &[("lower.txt", "l\n")]);
    let (middle, middle_commit) =
        record_change(root, &backend, &lower, "middle: flag on", &[("flag.txt", "on\n")]);
    let (_, upper_commit) = record_change(
        root,
        &backend,
        &middle,
        "upper: flag off again",
        &[("flag.txt", "off\n"), ("upper.txt", "u\n")],
    );
    let (squash, _) =
        record_change(root, &backend, &base, "lower (#1)", &[("lower.txt", "l\n")]);
    let (flag_on, _) =
        record_change(root, &backend, &squash, "someone turns the flag on", &[("flag.txt", "on\n")]);
    // Every commit of the rest in turn: the first one stands for itself.
    let rest = || {
        backend
            .lands_as_tip(root, "origin", "main", &middle_commit, &middle_commit, &upper_commit)
            .unwrap()
    };

    // Trunk without the landing: what the rest sits on is not on
    // trunk, and nothing can be said.
    assert_eq!(rest(), TipCheck::Unknown);
    // Landed, and nothing else moved: both ways agree.
    backend.move_bookmark(root, "main", &squash).unwrap();
    assert_eq!(rest(), TipCheck::Same);
    // Landed, and trunk has turned the flag on by itself.
    backend.move_bookmark(root, "main", &flag_on).unwrap();
    assert_eq!(
        rest(),
        TipCheck::Differs { paths: vec!["flag.txt".to_owned()], more: 0 }
    );
}

/// Trunk and a branch that merged each other before have two merge
/// bases, and "where the branch left trunk" has two answers. A merge
/// that then takes the branch in, keeps its last file and drops an
/// earlier change has to hold what came in from each of them: with
/// one answer picked, or none, the check looked at the last commit
/// only and the bookmark went.
#[test]
fn landed_check_asks_about_every_place_a_branch_left_trunk() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (a, _) = record_change(root, &backend, &first, "trunk side", &[("a.txt", "a\n")]);
    let (b, _) = record_change(root, &backend, &first, "topic side", &[("b.txt", "b\n")]);
    let merge = |parents: [&str; 2], files: &[(&str, &str)], description: &str| -> String {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let ids: Vec<CommitId> = parents
            .iter()
            .map(|p| resolve_change_commit(&repo, p).unwrap().id().clone())
            .collect();
        let store = repo.store().clone();
        let tree = file_tree(&store, files);
        let mut tx = repo.start_transaction();
        let commit = write_commit_with_tree(&mut tx, ids, description, tree);
        pollster::block_on(tx.commit("a merge commit")).unwrap();
        commit.id().hex()
    };
    // Each side takes the other in: from here on there are two.
    let both = [("a.txt", "a\n"), ("b.txt", "b\n"), ("file.txt", "one\n")];
    let on_trunk = merge([&a, &b], &both, "trunk takes the topic side in");
    let on_topic = merge([&b, &a], &both, "the topic takes trunk in");
    let (flag, _) =
        record_change(root, &backend, &on_topic, "topic: flag on", &[("flag.txt", "on\n")]);
    let (topic, head) =
        record_change(root, &backend, &flag, "topic: a file", &[("new.txt", "n\n")]);
    let (line, _) = record_change(root, &backend, &on_trunk, "other", &[("other.txt", "o\n")]);
    let partial = merge(
        [&line, &topic],
        &[
            ("a.txt", "a\n"),
            ("b.txt", "b\n"),
            ("file.txt", "one\n"),
            ("new.txt", "n\n"),
            ("other.txt", "o\n"),
        ],
        "Merge topic, without its flag",
    );
    let whole = merge(
        [&line, &topic],
        &[
            ("a.txt", "a\n"),
            ("b.txt", "b\n"),
            ("file.txt", "one\n"),
            ("flag.txt", "on\n"),
            ("new.txt", "n\n"),
            ("other.txt", "o\n"),
        ],
        "Merge pull request #1",
    );
    let by_head = |landing: &str| {
        backend.landed_check(root, "origin", "main", landing, &head, &head, &head).unwrap()
    };
    backend.move_bookmark(root, "main", &partial).unwrap();
    assert_eq!(
        by_head(&partial),
        LandedCheck::Missing { paths: vec!["flag.txt".to_owned()], more: 0 }
    );
    backend.move_bookmark(root, "main", &whole).unwrap();
    assert_eq!(by_head(&whole), LandedCheck::Landed);
}

/// Two flags make a feature, on top of a file it starts with. The
/// flags were written on two lines that trunk merged one by one before
/// it merged the feature, so the branch left trunk in two places, one
/// holding each flag. One tree has to hold everything the feature
/// brought, whichever span the caller names:
///
/// - The merge of the feature kept the first flag only, and a later
///   commit on trunk turned the first off and the second on. Each
///   place is accounted for somewhere, one at the merge and one at
///   trunk's tip, and at no time did trunk have both flags on.
/// - The merge kept both flags and dropped the file. Both places are
///   accounted for at the merge; the span the caller names, from below
///   the file, is not, and that span is what was asked before there
///   was more than one place to ask about.
#[test]
fn landed_check_wants_one_tree_to_hold_every_place_a_branch_left_trunk() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (off, _) = record_change(
        root,
        &backend,
        &first,
        "flags off",
        &[("flag1.txt", "off\n"), ("flag2.txt", "off\n")],
    );
    let (seed, seed_commit) =
        record_change(root, &backend, &off, "feature: its first file", &[("seed.txt", "s\n")]);
    let (one, _) =
        record_change(root, &backend, &seed, "feature: flag one", &[("flag1.txt", "on\n")]);
    let (two, _) =
        record_change(root, &backend, &seed, "feature: flag two", &[("flag2.txt", "on\n")]);
    let (other, _) = record_change(root, &backend, &off, "other", &[("other.txt", "o\n")]);
    // A merge of two commits with exactly these files.
    let merge = |parents: [&str; 2], files: &[(&str, &str)], description: &str| -> String {
        let (_write, _workspace, repo) = backend.load_repo_for_write(root).unwrap();
        let ids: Vec<CommitId> = parents
            .iter()
            .map(|p| resolve_change_commit(&repo, p).unwrap().id().clone())
            .collect();
        let store = repo.store().clone();
        let mut all = vec![("file.txt", "one\n")];
        all.extend_from_slice(files);
        all.sort();
        let tree = file_tree(&store, &all);
        let mut tx = repo.start_transaction();
        let commit = write_commit_with_tree(&mut tx, ids, description, tree);
        pollster::block_on(tx.commit("a merge commit")).unwrap();
        commit.id().hex()
    };
    let (on, no) = ("on\n", "off\n");
    // The feature's head: both lines, both flags on.
    let head = merge(
        [&one, &two],
        &[("flag1.txt", on), ("flag2.txt", on), ("seed.txt", "s\n")],
        "feature: both flags",
    );
    // Trunk takes each line in by itself, and leaves the second flag off.
    let trunk_files = [("flag1.txt", on), ("flag2.txt", no), ("other.txt", "o\n"), ("seed.txt", "s\n")];
    let with_one = merge([&other, &one], &trunk_files, "trunk takes flag one in");
    let with_two = merge([&with_one, &two], &trunk_files, "trunk takes flag two in, off");
    // Asked with the feature's whole span, and with its head alone.
    let whole_span = |landing: &str| {
        backend
            .landed_check(root, "origin", "main", landing, &head, &seed_commit, &head)
            .unwrap()
    };
    let by_head = |landing: &str| {
        backend.landed_check(root, "origin", "main", landing, &head, &head, &head).unwrap()
    };

    // The merge of the feature keeps the first flag only.
    let partial = merge([&with_two, &head], &trunk_files, "Merge feature, first flag only");
    let (swapped, _) = record_change(
        root,
        &backend,
        &partial,
        "swap the flags",
        &[("flag1.txt", "off\n"), ("flag2.txt", "on\n")],
    );
    let no_second = LandedCheck::Missing { paths: vec!["flag2.txt".to_owned()], more: 0 };
    backend.move_bookmark(root, "main", &partial).unwrap();
    assert_eq!(whole_span(&partial), no_second);
    assert_eq!(by_head(&partial), no_second);
    // With the flags swapped on trunk, each half is somewhere and the
    // whole is nowhere.
    backend.move_bookmark(root, "main", &swapped).unwrap();
    assert_eq!(whole_span(&partial), no_second);
    assert_eq!(by_head(&partial), no_second);

    // The merge keeps both flags and drops the file.
    let without_seed = merge(
        [&with_two, &head],
        &[("flag1.txt", on), ("flag2.txt", on), ("other.txt", "o\n")],
        "Merge feature, without its first file",
    );
    backend.move_bookmark(root, "main", &without_seed).unwrap();
    assert_eq!(
        whole_span(&without_seed),
        LandedCheck::Missing { paths: vec!["seed.txt".to_owned()], more: 0 }
    );
    // And the merge that keeps everything is a landing.
    let everything = merge(
        [&with_two, &head],
        &[("flag1.txt", on), ("flag2.txt", on), ("other.txt", "o\n"), ("seed.txt", "s\n")],
        "Merge pull request #1",
    );
    backend.move_bookmark(root, "main", &everything).unwrap();
    assert_eq!(whole_span(&everything), LandedCheck::Landed);
    assert_eq!(by_head(&everything), LandedCheck::Landed);
}

/// The sweep after a landing abandons the landed commits and nothing
/// may sit on them then: jj would rebase a child onto what was below
/// them, and its tree would lose what they hold. A change started on
/// one after the caller looked stops the sweep, with its tree as it
/// was.
#[test]
fn abandon_landed_refuses_while_a_change_sits_on_the_landed_commits() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (landed, landed_commit) =
        record_change(root, &backend, &first, "landed: flag on", &[("flag.txt", "on\n")]);
    let (follow, follow_commit) =
        record_change(root, &backend, &landed, "follow-up", &[("uses_flag.txt", "x\n")]);

    let err = backend
        .abandon_landed(root, std::slice::from_ref(&landed_commit))
        .unwrap_err();
    assert!(err.to_string().contains("on the landed commits"), "{err}");
    let snapshot = backend.open(root).unwrap();
    assert!(snapshot.nodes.iter().any(|n| n.id == landed), "nothing was abandoned");
    assert!(
        resolved_commit_id(root, &follow).starts_with(&follow_commit),
        "the follow-up is untouched"
    );
    assert_eq!(git(root, &["show", &format!("{follow_commit}:flag.txt")]), "on");

    // With nothing on them, they go.
    backend.rebase_change(root, &follow, &first).unwrap();
    backend
        .abandon_landed(root, std::slice::from_ref(&landed_commit))
        .unwrap();
    let snapshot = backend.open(root).unwrap();
    assert!(!snapshot.nodes.iter().any(|n| n.id == landed));
}

/// Cleanup after a landing deletes a bookmark only while it points at
/// the commit that landed. A bookmark that moved, by a rewrite or by
/// an edit the working copy has not recorded yet, stays.
#[test]
fn delete_bookmark_at_spares_a_bookmark_that_moved() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let commit_of = |id: &str| {
        let snapshot = backend.open(root).unwrap();
        snapshot.nodes.iter().find(|n| n.id == id).unwrap().commit_id.clone()
    };
    let (topic, planned) = record_change(root, &backend, &first, "topic", &[("t.txt", "t\n")]);
    backend.create_bookmark(root, "topic", &topic).unwrap();

    // Reworded since: the same change, another commit.
    backend.describe(root, &topic, "topic, reworded").unwrap();
    let err = backend.delete_bookmark_at(root, "topic", &planned).unwrap_err();
    assert!(err.to_string().contains("no longer points at"), "{err}");
    assert!(backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "topic"));

    // Edited in the working copy, with nothing having recorded the
    // edit yet: the mutation records it first, and then refuses.
    backend.edit_change(root, &topic).unwrap();
    let planned = commit_of(&topic);
    std::fs::write(root.join("late.txt"), "late\n").unwrap();
    let err = backend.delete_bookmark_at(root, "topic", &planned).unwrap_err();
    assert!(err.to_string().contains("no longer points at"), "{err}");
    assert!(backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "topic"));

    // Unmoved, it goes.
    let planned = commit_of(&topic);
    backend.delete_bookmark_at(root, "topic", &planned).unwrap();
    assert!(!backend.open(root).unwrap().bookmarks.iter().any(|b| b.name == "topic"));
}

/// Cleanup abandons landed changes by commit id, so a change edited
/// since (here in the working copy, not yet recorded) is refused
/// whole and nothing is lost.
#[test]
fn abandoning_by_commit_id_refuses_a_change_edited_since() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let root = dir.path();
    let first = build_colocated_repo(root, &backend);
    let (lower, lower_commit) =
        record_change(root, &backend, &first, "lower", &[("l.txt", "l\n")]);
    let (upper, upper_commit) =
        record_change(root, &backend, &lower, "upper", &[("u.txt", "u\n")]);
    backend.edit_change(root, &upper).unwrap();
    std::fs::write(root.join("late.txt"), "late\n").unwrap();

    let err = backend
        .abandon_changes(root, &[upper_commit, lower_commit.clone()])
        .unwrap_err();
    assert!(err.to_string().contains("has been rewritten"), "{err}");
    let snapshot = backend.open(root).unwrap();
    assert!(snapshot.nodes.iter().any(|n| n.id == lower));
    assert!(snapshot.nodes.iter().any(|n| n.id == upper));
    assert!(root.join("late.txt").exists());
    // The untouched one alone still goes.
    backend.abandon_changes(root, &[lower_commit]).unwrap();
    assert!(!backend.open(root).unwrap().nodes.iter().any(|n| n.id == lower));
    assert!(root.join("late.txt").exists());
}

fn build_conflicted_repo(root: &Path, backend: &JjBackend) -> (String, String, String) {
    conflicting_notes(root, backend, "base\n", "ours\n", "theirs\n")
}

fn conflicting_notes(
    root: &Path,
    backend: &JjBackend,
    base: &str,
    ours: &str,
    theirs_text: &str,
) -> (String, String, String) {
    let settings = test_settings();
    let (_workspace, repo) =
        pollster::block_on(Workspace::init_simple(&settings, root, DEFAULT)).unwrap();
    let store = repo.store().clone();
    let root_commit_id = store.root_commit_id().clone();
    let mut tx = repo.start_transaction();
    let base = write_commit_with_tree(
        &mut tx,
        vec![root_commit_id],
        "base: shared notes",
        file_tree(&store, &[("notes.txt", base)]),
    );
    tx.repo_mut()
        .set_local_bookmark_target(RefName::new("main"), RefTarget::normal(base.id().clone()));
    let _ours = write_commit_with_tree(
        &mut tx,
        vec![base.id().clone()],
        "feat: ours",
        file_tree(&store, &[("notes.txt", ours)]),
    );
    let theirs = write_commit_with_tree(
        &mut tx,
        vec![base.id().clone()],
        "feat: theirs",
        file_tree(&store, &[("notes.txt", theirs_text)]),
    );
    write_commit_with_tree(
        &mut tx,
        vec![theirs.id().clone()],
        "docs: readme only",
        file_tree(&store, &[("notes.txt", theirs_text), ("README.md", "hi\n")]),
    );
    pollster::block_on(tx.commit("set up conflicting siblings")).unwrap();

    let before = backend.open(root).unwrap();
    assert!(before.conflicts.is_empty());
    let ours_id = node_by_description(&before, "feat: ours").id.clone();
    let theirs_id = node_by_description(&before, "feat: theirs").id.clone();
    let child_id = node_by_description(&before, "docs: readme only").id.clone();
    backend.rebase_change(root, &theirs_id, &ours_id).unwrap();
    (ours_id, theirs_id, child_id)
}

#[test]
fn resolve_regions_preserves_bytes_rejects_stale_choices_and_undoes_per_file() {
    use RegionChoice::*;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let backend = test_backend();
    let text = |side: &str| format!("{side}\r\n{}end {side}", "common\r\n".repeat(10));
    let (_, id, child) =
        conflicting_notes(root, &backend, &text("base"), &text("a"), &text("b"));
    backend.edit_change(root, &id).unwrap();
    let revision = || {
        let diff = backend.change_diff(root, &id).unwrap();
        let FileDiffContent::Conflict {
            revision: Some(key),
            ..
        } = &diff.files[0].content
        else {
            panic!("missing conflict")
        };
        key.clone()
    };
    let read = || std::fs::read_to_string(root.join("notes.txt")).unwrap();
    let apply = |key: &str, choices: &[_]| {
        backend.resolve_regions(root, &id, "notes.txt", key, choices)
    };
    let before = revision();
    // A partial resolution in a child changes its conflict even when
    // both commits still have a conflict at that path.
    backend
        .resolve_regions(root, &child, "notes.txt", &before, &[Some(Both), None])
        .unwrap();
    let partial = backend.open(root).unwrap();
    assert_eq!(partial.conflicts.len(), 2);
    assert!(partial.conflicts.iter().all(|c| c.inherited.is_empty()));
    backend.undo(root).unwrap();
    let original = read();
    let operations = || backend.open(root).unwrap().operations.len();
    let count = operations();
    assert!(apply(&before, &[None, None]).is_err());
    assert!(apply(&before, &[Some(Both)]).is_err());
    assert!(apply(&before, &[Some(Side(2)), None]).is_err());
    assert_eq!(operations(), count);

    apply(&before, &[Some(Side(0)), None]).unwrap();
    assert_eq!(operations(), count + 1);
    assert!(read().starts_with("a\r\ncommon\r\n"));
    assert_eq!(read().matches("<<<<<<<").count(), 1);
    assert!(apply(&before, &[Some(Both)]).is_err());
    assert_eq!(operations(), count + 1);
    apply(&revision(), &[Some(Side(1))]).unwrap();
    assert_eq!(read(), text("a").replace("end a", "end b"));

    backend.undo(root).unwrap();
    assert_eq!(read().matches("<<<<<<<").count(), 1);
    backend.undo(root).unwrap();
    assert_eq!(read(), original);
    apply(&revision(), &[Some(Base), Some(Both)]).unwrap();
    assert_eq!(read(), text("base").replace("end base", "end a\nend b"));
    backend.undo(root).unwrap();
    assert_eq!(read(), original);
}

/// Points the repo's `ui.merge-editor` at a fake tool: a shell script
/// with `body` (temp files arrive as `$1`=base `$2`=left `$3`=right
/// `$4`=output). The script lives outside the workspace so running it
/// never dirties the working copy. `tool_config` appends extra
/// `[merge-tools.fake]` keys.
#[cfg(unix)]
fn install_fake_merge_tool(root: &Path, scratch: &Path, body: &str, tool_config: &str) {
    let script = scratch.join("fake-merge-tool.sh");
    std::fs::write(&script, format!("#!/bin/sh\n{body}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    write_repo_config(
        root,
        &format!(
            "ui.merge-editor = \"fake\"\n[merge-tools.fake]\nprogram = \"{}\"\n\
             merge-args = [\"$base\", \"$left\", \"$right\", \"$output\"]\n{tool_config}",
            script.display()
        ),
    );
}

#[test]
#[cfg(unix)]
fn resolve_conflict_records_the_tools_output_and_rebases_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, child_id) = build_conflicted_repo(dir.path(), &backend);
    // The tool sees all three sides read-only and saves a merge; the
    // capture files pin what the temp files actually contained.
    install_fake_merge_tool(
        dir.path(),
        scratch.path(),
        &format!(
            "cp \"$1\" {s}/got_base; cp \"$2\" {s}/got_left; cp \"$3\" {s}/got_right\n\
             printf 'merged\\n' > \"$4\"",
            s = scratch.path().display()
        ),
        "",
    );
    let before = backend.open(dir.path()).unwrap();
    assert_eq!(before.resolve_tool.as_deref(), Some("fake"));
    assert_eq!(before.conflicts.len(), 2, "theirs and its child are conflicted");
    let theirs_commit = node_by_description(&before, "feat: theirs").commit_id.clone();

    let outcome = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(outcome.summary, format!("Resolved notes.txt in {theirs_id}"));
    assert_eq!(outcome.target_change.as_deref(), Some(theirs_id.as_str()));

    // The tool got the real sides: the shared base and the two rewrites.
    let read = |name: &str| std::fs::read_to_string(scratch.path().join(name)).unwrap();
    assert_eq!(read("got_base"), "base\n");
    let sides = [read("got_left"), read("got_right")];
    assert!(sides.contains(&"ours\n".to_owned()), "sides: {sides:?}");
    assert!(sides.contains(&"theirs\n".to_owned()), "sides: {sides:?}");

    // The conflict is gone — and the child, which carried the inherited
    // conflict in a file it never touched, auto-resolved through the
    // descendant rebase (its side never diverged from the parent's).
    let after = backend.open(dir.path()).unwrap();
    assert!(after.conflicts.is_empty(), "got {:?}", after.conflicts);
    for id in [&theirs_id, &child_id] {
        assert!(!after.nodes.iter().find(|n| &n.id == id).unwrap().has_conflict);
    }
    assert_eq!(
        after.operations[0].description,
        format!("Resolve conflicts in commit {}", full_commit_hex(&after, &theirs_commit)),
    );
    // The rewritten change now diffs as plain resolved content.
    let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
    let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert!(!file.has_conflict);
    let FileDiffContent::Text { hunks, .. } = &file.content else {
        panic!("expected text content");
    };
    let added: Vec<String> = hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter(|l| l.kind == DiffLineKind::Added)
        .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
        .collect();
    assert_eq!(added, vec!["merged"]);
}

/// The full commit hex for an operation-description assertion: the
/// snapshot only carries the short id, so match by prefix against the
/// recorded description.
fn full_commit_hex(snapshot: &RepoSnapshot, short_commit_id: &str) -> String {
    let op = &snapshot.operations[0];
    let hex = op
        .description
        .rsplit(' ')
        .next()
        .unwrap_or_default()
        .to_owned();
    assert!(
        hex.starts_with(short_commit_id),
        "operation \u{201c}{}\u{201d} does not name commit {short_commit_id}",
        op.description
    );
    hex
}

#[test]
#[cfg(unix)]
fn resolve_conflict_on_the_working_copy_updates_the_disk() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
    install_fake_merge_tool(dir.path(), scratch.path(), "printf 'merged\\n' > \"$4\"", "");

    // Make the conflicted change the working copy: the conflict
    // materializes into the file on disk as marker lines.
    backend.edit_change(dir.path(), &theirs_id).unwrap();
    let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
    assert!(on_disk.contains("<<<<<<<"), "markers materialized, got: {on_disk}");

    let outcome = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap();
    assert!(outcome.operation_id.is_some());

    // The rewritten working copy checked out: the disk has the merge.
    let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
    assert_eq!(on_disk, "merged\n");
    let after = backend.open(dir.path()).unwrap();
    assert!(after.conflicts.is_empty());
}

#[test]
#[cfg(unix)]
fn resolve_conflict_parses_markers_left_by_editing_tools() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
    // A tool that edits conflict markers in place: `$output` arrives
    // pre-populated with the materialized conflict; the tool appends a
    // line and leaves the markers, i.e. resolves nothing but changes
    // the file — a partial resolution.
    install_fake_merge_tool(
        dir.path(),
        scratch.path(),
        &format!(
            "cp \"$4\" {s}/got_output; printf 'trailer\\n' >> \"$4\"",
            s = scratch.path().display()
        ),
        "merge-tool-edits-conflict-markers = true\n",
    );

    let outcome = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(
        outcome.summary,
        format!("Partially resolved notes.txt in {theirs_id} — conflicts remain")
    );

    // The output really was pre-populated with markers, and the change
    // still renders as conflicted afterwards.
    let got = std::fs::read_to_string(scratch.path().join("got_output")).unwrap();
    assert!(got.contains("<<<<<<<"), "pre-populated output, got: {got}");
    let after = backend.open(dir.path()).unwrap();
    assert!(after
        .conflicts
        .iter()
        .any(|c| c.node_id.as_deref() == Some(theirs_id.as_str())
            && c.paths == vec!["notes.txt"]));
}

#[test]
#[cfg(unix)]
fn resolve_conflict_refusals_record_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
    let ops_before = backend.open(dir.path()).unwrap().operations.len();

    // The tool was closed without completing (nonzero exit).
    install_fake_merge_tool(dir.path(), scratch.path(), "exit 1", "");
    let err = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap_err();
    assert!(err.to_string().contains("closed without completing"), "got {err}");

    // The tool exited fine but never wrote the output file.
    install_fake_merge_tool(dir.path(), scratch.path(), "exit 0", "");
    let err = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap_err();
    assert!(err.to_string().contains("without saving"), "got {err}");

    // Not a conflict / not a file / immutable target — refused before
    // any tool launches.
    install_fake_merge_tool(dir.path(), scratch.path(), "printf 'x\\n' > \"$4\"", "");
    let err = backend
        .resolve_conflict(dir.path(), &ours_id, "notes.txt")
        .unwrap_err();
    assert!(err.to_string().contains("has no conflict"), "got {err}");
    let err = backend
        .resolve_conflict(dir.path(), &theirs_id, "missing.txt")
        .unwrap_err();
    assert!(err.to_string().contains("does not exist"), "got {err}");
    let snapshot = backend.open(dir.path()).unwrap();
    let base_id = node_by_description(&snapshot, "base: shared notes").id.clone();
    let err = backend
        .resolve_conflict(dir.path(), &base_id, "notes.txt")
        .unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");

    // Config that cannot run: a bare unknown tool name, and the CLI's
    // builtin TUI editor Jiji cannot host. Both refuse without spawning.
    write_repo_config(dir.path(), "ui.merge-editor = \"sometool\"\n");
    let err = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap_err();
    assert!(err.to_string().contains("merge-args"), "got {err}");
    write_repo_config(dir.path(), "ui.merge-editor = \":builtin\"\n");
    let err = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap_err();
    assert!(err.to_string().contains("Jiji cannot run"), "got {err}");
    // A broken tool config also hides the snapshot's Resolve affordance
    // instead of failing the snapshot.
    let snapshot = backend.open(dir.path()).unwrap();
    assert_eq!(snapshot.resolve_tool, None);

    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations.len(), ops_before, "no operation recorded");
}

#[test]
#[cfg(unix)]
fn resolve_conflict_refuses_when_the_file_changed_under_the_tool() {
    let dir = tempfile::tempdir().unwrap();
    let scratch = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);
    backend.edit_change(dir.path(), &theirs_id).unwrap();

    // While the merge window is "open", the user also edits the
    // conflicted file on disk. The post-tool sync snapshots that edit,
    // so the conflict the tool resolved is no longer what the change
    // holds — recording the tool's output would silently discard the
    // manual edit. The CLI would clobber it; Jiji refuses.
    install_fake_merge_tool(
        dir.path(),
        scratch.path(),
        &format!(
            "printf 'merged\\n' > \"$4\"\nprintf 'sneaky edit\\n' >> \"{}\"",
            dir.path().join("notes.txt").display()
        ),
        "",
    );
    let err = backend
        .resolve_conflict(dir.path(), &theirs_id, "notes.txt")
        .unwrap_err();
    assert!(
        err.to_string().contains("changed while the merge tool was open"),
        "got {err}"
    );

    // The manual edit survived — on disk and snapshotted into `@`.
    let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
    assert!(on_disk.contains("sneaky edit"));
    let after = backend.open(dir.path()).unwrap();
    assert!(after.operations[0].is_snapshot, "the sneaky edit was snapshotted");
    assert!(
        after.conflicts.iter().any(|c| c.node_id.as_deref() == Some(theirs_id.as_str())),
        "the conflict is still recorded"
    );
}

#[test]
fn resolve_conflict_take_theirs_keeps_the_rebased_side() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, child_id) = build_conflicted_repo(dir.path(), &backend);
    let before = backend.open(dir.path()).unwrap();
    assert_eq!(before.conflicts.len(), 2, "theirs and its child are conflicted");
    let theirs_commit = node_by_description(&before, "feat: theirs").commit_id.clone();

    // No merge tool needed: taking a side works with nothing configured.
    let outcome = backend
        .resolve_conflict_take(dir.path(), &theirs_id, "notes.txt", ConflictSide::Theirs)
        .unwrap();
    assert!(outcome.operation_id.is_some());
    assert_eq!(
        outcome.summary,
        format!("Resolved notes.txt in {theirs_id} by taking theirs")
    );
    assert_eq!(outcome.target_change.as_deref(), Some(theirs_id.as_str()));

    // Side #2 is the rebased revision's content; the conflict is gone
    // and the child auto-resolved through the descendant rebase.
    let after = backend.open(dir.path()).unwrap();
    assert!(after.conflicts.is_empty(), "got {:?}", after.conflicts);
    for id in [&theirs_id, &child_id] {
        assert!(!after.nodes.iter().find(|n| &n.id == id).unwrap().has_conflict);
    }
    assert_eq!(
        after.operations[0].description,
        format!("Resolve conflicts in commit {}", full_commit_hex(&after, &theirs_commit)),
    );
    let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
    let file = diff.files.iter().find(|f| f.path == "notes.txt").unwrap();
    assert!(!file.has_conflict);
    let FileDiffContent::Text { hunks, .. } = &file.content else {
        panic!("expected text content");
    };
    let added: Vec<String> = hunks
        .iter()
        .flat_map(|h| &h.lines)
        .filter(|l| l.kind == DiffLineKind::Added)
        .map(|l| l.segments.iter().map(|s| s.text.as_str()).collect())
        .collect();
    assert_eq!(added, vec!["theirs"]);
}

#[test]
fn resolve_conflict_take_ours_updates_the_disk_and_undoes() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();
    let (_ours_id, theirs_id, _child_id) = build_conflicted_repo(dir.path(), &backend);

    // Make the conflicted change the working copy so the take's effect
    // is visible on disk.
    backend.edit_change(dir.path(), &theirs_id).unwrap();
    let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
    assert!(on_disk.contains("<<<<<<<"), "markers materialized, got: {on_disk}");

    // Side #1 is the rebase destination's content — the change's own
    // version is discarded, so the file drops out of its diff entirely.
    let outcome = backend
        .resolve_conflict_take(dir.path(), &theirs_id, "notes.txt", ConflictSide::Ours)
        .unwrap();
    assert_eq!(
        outcome.summary,
        format!("Resolved notes.txt in {theirs_id} by taking ours")
    );
    let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
    assert_eq!(on_disk, "ours\n");
    let after = backend.open(dir.path()).unwrap();
    assert!(after.conflicts.is_empty());
    let diff = backend.change_diff(dir.path(), &theirs_id).unwrap();
    assert!(
        diff.files.iter().all(|f| f.path != "notes.txt"),
        "taking the parent side leaves no diff for the file"
    );

    // The op log undoes the take: the conflict (and its markers on
    // disk) come back.
    let op_id = outcome.operation_id.unwrap();
    backend.revert_operation(dir.path(), &op_id).unwrap();
    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.conflicts.len(), 2, "got {:?}", after.conflicts);
    assert!(after.nodes.iter().find(|n| n.id == theirs_id).unwrap().has_conflict);
    let on_disk = std::fs::read_to_string(dir.path().join("notes.txt")).unwrap();
    assert!(on_disk.contains("<<<<<<<"), "markers rematerialized, got: {on_disk}");
}

#[test]
fn resolve_conflict_take_refuses_many_sided_conflicts() {
    let dir = tempfile::tempdir().unwrap();
    let backend = test_backend();

    let (a_id, c_id) = three_sided_notes(dir.path(), &backend);
    let before = backend.open(dir.path()).unwrap();
    assert!(
        before.conflicts.iter().any(|c| c.node_id.as_deref() == Some(c_id.as_str())),
        "C is conflicted, got {:?}",
        before.conflicts
    );
    let ops_before = before.operations.len();

    let err = backend
        .resolve_conflict_take(dir.path(), &c_id, "notes.txt", ConflictSide::Ours)
        .unwrap_err();
    assert!(err.to_string().contains("has 3 sides"), "got {err}");

    // The refusals shared with the external-tool path answer the same
    // way without a tool configured: clean changes and immutable ones.
    let err = backend
        .resolve_conflict_take(dir.path(), &a_id, "notes.txt", ConflictSide::Ours)
        .unwrap_err();
    assert!(err.to_string().contains("has no conflict"), "got {err}");
    let base_id = node_by_description(&before, "base: shared notes").id.clone();
    let err = backend
        .resolve_conflict_take(dir.path(), &base_id, "notes.txt", ConflictSide::Theirs)
        .unwrap_err();
    assert!(matches!(err, BackendError::ImmutableChange(_)), "got {err:?}");

    let after = backend.open(dir.path()).unwrap();
    assert_eq!(after.operations.len(), ops_before, "no operation recorded");
}
