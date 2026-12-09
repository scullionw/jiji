//! The backend host: everything the interface asks of a repo, off the UI
//! thread.
//!
//! Calls stay thin over the `RepoBackend` boundary in `jiji-core`: validate,
//! call, store the latest snapshot on its session, and publish it so every
//! surface refreshes from the same immutable state. Several repos can be
//! open at once (the tabs), so state is a session map keyed by the canonical
//! repo path and every repo-scoped call names its repo. Published snapshots
//! travel whole over [`HostEvent`]; the app routes each to the matching tab,
//! so background repos (watcher ticks, a pinned auto-land job's mutations)
//! stay fresh without owning the screen.
//!
//! Every method here blocks (disk, subprocesses, the network): call them
//! from the background executor, never from a render or an event handler.

pub mod autoland;
pub mod cli;
pub mod forge;
pub mod integrations;
pub mod license;
pub mod update;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};

use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
use jiji_core::snapshot::{MutationOutcome, SnapshotView};
use jiji_core::{BackendError, JjBackend, MockBackend, RepoBackend, RepoSnapshot, RepoWatcher};
use jiji_forge::AutoLandStatus;

use self::autoland::AutoLandHost;
use self::forge::{Forge, ForgeState};

/// A refusal the interface can render: a stable code plus the message.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandError {
    pub code: String,
    pub message: String,
    /// The folder the error is about, when the UI can act on it (the Git
    /// root that `git_repo_without_jj` offers to set jj up in).
    pub path: Option<String>,
}

impl CommandError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            path: None,
        }
    }
}

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl From<BackendError> for CommandError {
    fn from(err: BackendError) -> Self {
        let mut command = Self::new(err.code(), err.to_string());
        if let BackendError::GitRepoWithoutJj(root) = &err {
            command.path = Some(root.clone());
        }
        command
    }
}

impl From<jiji_forge::ForgeError> for CommandError {
    fn from(err: jiji_forge::ForgeError) -> Self {
        Self::new(err.code(), err.to_string())
    }
}

pub type HostResult<T> = Result<T, CommandError>;

/// What the host tells the interface without being asked.
pub enum HostEvent {
    /// A repo's snapshot changed (a mutation, a watcher tick, a re-sync).
    Snapshot(Arc<RepoSnapshot>),
    /// The auto-land records changed; carries every status the host knows.
    AutoLand(Vec<AutoLandStatus>),
}

/// One open repo (one tab): its latest snapshot, the view lens its
/// snapshots render, and the watcher that keeps it fresh while other tabs
/// own the screen.
struct RepoSession {
    snapshot: Arc<RepoSnapshot>,
    view: SnapshotView,
    /// Held for its lifetime only: dropping the session stops the watcher.
    _watcher: Option<RepoWatcher>,
}

pub struct Host {
    backend: Box<dyn RepoBackend>,
    /// Sessions keyed by the canonical repo path (`snapshot.repo_path`).
    sessions: Mutex<HashMap<String, RepoSession>>,
    events: UnboundedSender<HostEvent>,
    pub(crate) forge: ForgeState,
    pub(crate) autoland: AutoLandHost,
    data_dir: PathBuf,
    this: Weak<Host>,
}

impl Host {
    pub fn new(data_dir: PathBuf) -> (Arc<Self>, UnboundedReceiver<HostEvent>) {
        // The mock stays available for UI work against stable, fabricated data.
        let backend: Box<dyn RepoBackend> = match std::env::var("JIJI_MOCK_BACKEND").as_deref() {
            Ok("1") => {
                log::info!("JIJI_MOCK_BACKEND=1 set; serving mock snapshots");
                Box::new(MockBackend::default())
            }
            // The same repository after a fetch that moved trunk on.
            Ok("behind") => {
                log::info!("JIJI_MOCK_BACKEND=behind set; serving mock snapshots, behind trunk");
                Box::new(MockBackend::behind_trunk())
            }
            _ => Box::new(JjBackend::default()),
        };
        let forge: Box<dyn Forge> = if let Some(double) = mock_forge() {
            log::info!("JIJI_MOCK_FORGE set; Publish is answered by the test double");
            mock_forge_pushed(backend.as_ref());
            double
        } else if std::env::var("JIJI_OFFLINE").as_deref() == Ok("1") {
            log::info!("JIJI_OFFLINE=1 set; no forge token is looked up or used");
            Box::new(forge::Offline)
        } else {
            Box::new(forge::GitHub)
        };
        Self::with_backend(backend, forge, data_dir)
    }

    pub fn with_backend(
        backend: Box<dyn RepoBackend>,
        forge: Box<dyn Forge>,
        data_dir: PathBuf,
    ) -> (Arc<Self>, UnboundedReceiver<HostEvent>) {
        let (events, receiver) = unbounded();
        let host = Arc::new_cyclic(|this| Self {
            backend,
            sessions: Mutex::new(HashMap::new()),
            events,
            forge: ForgeState::new(forge),
            autoland: AutoLandHost::new(),
            data_dir,
            this: this.clone(),
        });
        // A job record that survived the last session loads before any
        // surface asks, so the shell can offer "interrupted — resume?".
        host.autoland.load_persisted(&host.autoland_path());
        (host, receiver)
    }

    pub fn backend(&self) -> &dyn RepoBackend {
        self.backend.as_ref()
    }

    pub(crate) fn autoland_path(&self) -> PathBuf {
        self.data_dir.join("autoland.json")
    }

    pub(crate) fn emit(&self, event: HostEvent) {
        // The receiver only goes away with the app.
        let _ = self.events.unbounded_send(event);
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, RepoSession>> {
        self.sessions.lock().expect("repo sessions lock poisoned")
    }

    fn session_view(&self, path: &str) -> Option<SnapshotView> {
        self.sessions().get(path).map(|s| s.view.clone())
    }

    /// The lens refreshes should render for `path`: the session's chosen
    /// one, or the default for a repo not open yet.
    fn view_for(&self, path: &str) -> SnapshotView {
        self.session_view(path).unwrap_or_default()
    }

    /// Store the snapshot on its session (when one is open — a closed
    /// tab's late publish only emits) and broadcast it. A republish equal
    /// to what the session already holds keeps the allocation it has, so
    /// the interface can tell "nothing changed" by pointer.
    fn publish(&self, snapshot: RepoSnapshot) -> Arc<RepoSnapshot> {
        let shared = {
            let mut sessions = self.sessions();
            match sessions.get_mut(&snapshot.repo_path) {
                Some(session) if *session.snapshot == snapshot => session.snapshot.clone(),
                Some(session) => {
                    session.snapshot = Arc::new(snapshot);
                    session.snapshot.clone()
                }
                None => Arc::new(snapshot),
            }
        };
        self.emit(HostEvent::Snapshot(shared.clone()));
        shared
    }

    /// Post-mutation reload: the mutation already synced the working copy
    /// and git state, so this only reads and republishes.
    fn load_and_publish(&self, path: &str) -> HostResult<Arc<RepoSnapshot>> {
        let snapshot = self
            .backend
            .open_with(Path::new(path), &self.view_for(path))?;
        Ok(self.publish(snapshot))
    }

    /// Watch the repo so edits, CLI commands, and git ref moves refresh the
    /// snapshot without ⌘R — for background tabs too. Failing to watch only
    /// loses the automation, so it logs instead of failing the open.
    fn start_watcher(&self, path: &str) -> Option<RepoWatcher> {
        let host = self.this.clone();
        let repo_path = path.to_owned();
        self.backend
            .watch(
                Path::new(path),
                Box::new(move || {
                    if let Some(host) = host.upgrade() {
                        host.auto_refresh(&repo_path);
                    }
                }),
            )
            .unwrap_or_else(|err| {
                log::warn!("repo watching unavailable: {err}");
                None
            })
    }

    /// One watcher tick: refresh and publish only when something actually
    /// changed. Runs on the watcher thread; concurrent jj access from
    /// commands is safe the same way two CLI processes are. A session
    /// closed since the tick was queued is left alone.
    fn auto_refresh(&self, path: &str) {
        let Some(view) = self.session_view(path) else {
            return;
        };
        match self.backend.refresh_with(Path::new(path), &view) {
            Ok(snapshot) => {
                let unchanged = self
                    .sessions()
                    .get(path)
                    .is_some_and(|session| *session.snapshot == snapshot);
                if !unchanged {
                    self.publish(snapshot);
                }
            }
            // Transient by nature (lock contention with a running CLI
            // command); the next relevant change retries.
            Err(err) => log::warn!("auto-refresh failed: {err}"),
        }
    }

    /// Open a repo — or re-sync one that is already open (the session
    /// keeps its chosen view lens). A fresh repo starts on the default lens
    /// and gets its own watcher.
    pub fn open_repo(&self, path: &str) -> HostResult<Arc<RepoSnapshot>> {
        let path = resolve_open_path(path);
        let mut snapshot = self
            .backend
            .refresh_with(Path::new(&path), &self.view_for(&path))?;
        // The requested path may still be an alias of the canonical root
        // (a symlink, a non-canonical spelling). When the canonical repo is
        // already open under a chosen lens, re-render under that lens
        // instead of clobbering it.
        if snapshot.repo_path != path {
            if let Some(view) = self.session_view(&snapshot.repo_path) {
                if view != snapshot.view {
                    snapshot = self
                        .backend
                        .refresh_with(Path::new(&snapshot.repo_path), &view)?;
                }
            }
        }
        let canonical = snapshot.repo_path.clone();
        if !self.sessions().contains_key(&canonical) {
            // Start watching before the session exists: the watcher takes a
            // moment to arm and must not hold the sessions lock meanwhile.
            let watcher = self.start_watcher(&canonical);
            let mut sessions = self.sessions();
            if !sessions.contains_key(&canonical) {
                sessions.insert(
                    canonical.clone(),
                    RepoSession {
                        snapshot: Arc::new(snapshot.clone()),
                        view: snapshot.view.clone(),
                        _watcher: watcher,
                    },
                );
            }
        }
        Ok(self.publish(snapshot))
    }

    /// Set jj up in a plain Git repository — `jj git init --colocate` at
    /// the Git root enclosing `path` — and return that root for
    /// `open_repo`. Only ever runs from an explicit confirmation.
    pub fn init_jj_repo(&self, path: &str) -> HostResult<String> {
        let root = jiji_core::backend::git_root_for(Path::new(path)).ok_or_else(|| {
            CommandError::new(
                "not_a_git_repo",
                format!("{path} is not inside a Git repository"),
            )
        })?;
        self.backend.init_colocated(&root)?;
        Ok(root.to_string_lossy().into_owned())
    }

    /// Close a repo's session (its tab closed): the watcher stops and the
    /// cached snapshot drops. A live auto-land job pinned to this repo is
    /// detached first — its record survives as interrupted, so reopening
    /// the repo offers Resume.
    pub fn close_repo(&self, repo_path: &str) {
        self.autoland.detach_for(repo_path);
        // Dropped outside the lock: stopping a watcher joins its thread.
        let session = self.sessions().remove(repo_path);
        drop(session);
    }

    /// Bring the repo up to date like running a jj command would (snapshot
    /// working-copy edits, import externally-moved git state), then publish.
    pub fn refresh_snapshot(&self, repo_path: &str) -> HostResult<Arc<RepoSnapshot>> {
        self.require_open(repo_path)?;
        let snapshot = self
            .backend
            .refresh_with(Path::new(repo_path), &self.view_for(repo_path))?;
        Ok(self.publish(snapshot))
    }

    /// Switch the view lens snapshots render. A custom revset that fails
    /// to parse or resolve refuses with `revset_invalid` and leaves both
    /// the stored view and the published snapshot untouched.
    pub fn set_snapshot_view(
        &self,
        repo_path: &str,
        view: SnapshotView,
    ) -> HostResult<Arc<RepoSnapshot>> {
        self.require_open(repo_path)?;
        let snapshot = self.backend.refresh_with(Path::new(repo_path), &view)?;
        if let Some(session) = self.sessions().get_mut(repo_path) {
            session.view = view;
        }
        Ok(self.publish(snapshot))
    }

    /// The latest published snapshot of one repo — what the user currently
    /// sees in its tab.
    pub fn snapshot_for(&self, path: &str) -> Option<Arc<RepoSnapshot>> {
        self.sessions().get(path).map(|s| s.snapshot.clone())
    }

    /// Git remotes of an open repo's latest snapshot; empty when it is not
    /// open. What forge detection reads.
    pub(crate) fn current_git_remotes(&self, path: &str) -> Vec<jiji_core::snapshot::GitRemote> {
        self.sessions()
            .get(path)
            .map(|s| s.snapshot.git_remotes.clone())
            .unwrap_or_default()
    }

    /// Publishing walks complete local stacks regardless of the graph's
    /// selected revset. Reading this never changes that view or the repo.
    pub fn workflow_snapshot(&self, path: &str) -> Result<Arc<RepoSnapshot>, BackendError> {
        let snapshot = self
            .snapshot_for(path)
            .ok_or_else(|| BackendError::MutationFailed("This repository is not open".into()))?;
        if matches!(
            snapshot.view,
            SnapshotView::Workstreams | SnapshotView::Team | SnapshotView::Recent
        ) {
            Ok(snapshot)
        } else {
            self.backend.open(Path::new(path)).map(Arc::new)
        }
    }

    /// Refuse repo-scoped work on a repo that is not open: a command
    /// arriving for a closed tab is a routing bug, and refusing keeps it
    /// visible.
    pub(crate) fn require_open(&self, path: &str) -> HostResult<()> {
        if self.sessions().contains_key(path) {
            Ok(())
        } else {
            Err(CommandError::new(
                "no_repo_open",
                "This repository is not open",
            ))
        }
    }

    /// The first of `candidates` existing as a text file in the trunk
    /// tree — how forge planning reads the repo's PR template.
    pub(crate) fn trunk_text_file(
        &self,
        path: &str,
        candidates: &[String],
    ) -> Option<(String, String)> {
        self.backend
            .trunk_text_file(Path::new(path), candidates)
            .unwrap_or_else(|err| {
                log::warn!("could not probe trunk for a PR template: {err}");
                None
            })
    }

    /// The shape every write shares: run the backend mutation against its
    /// repo, refresh the snapshot (published to all surfaces), and return
    /// the operation breadcrumb. The path is pinned by the caller, so a
    /// mutation in flight when another tab takes the screen still lands in
    /// its own repo.
    ///
    /// A mutation that is refused refreshes too. Every mutation starts by
    /// bringing the repository up to date (a file saved since the last
    /// look is recorded in the working copy, as its own operation), and
    /// some refuse because of what that found: the surface that asked
    /// shows the refusal over the state it was refused in, not the one
    /// before. Nothing else would bring that state where no watcher runs.
    pub fn mutate(
        &self,
        path: &str,
        action: impl FnOnce(&dyn RepoBackend, &Path) -> Result<MutationOutcome, BackendError>,
    ) -> HostResult<MutationOutcome> {
        self.mutate_and_show(path, action).0
    }

    /// [`Host::mutate`], answering with the snapshot its refresh published
    /// as well: whoever shows the outcome puts that snapshot on screen
    /// first, whether the mutation ran or was refused. `None` only when
    /// the refresh itself failed.
    pub fn mutate_and_show(
        &self,
        path: &str,
        action: impl FnOnce(&dyn RepoBackend, &Path) -> Result<MutationOutcome, BackendError>,
    ) -> (HostResult<MutationOutcome>, Option<Arc<RepoSnapshot>>) {
        match action(self.backend.as_ref(), Path::new(path)) {
            Ok(outcome) => match self.load_and_publish(path) {
                Ok(snapshot) => (Ok(outcome), Some(snapshot)),
                Err(err) => (Err(err), None),
            },
            Err(refused) => {
                // The refusal is the news; a refresh that fails as well
                // has nothing to add to it.
                let snapshot = self
                    .load_and_publish(path)
                    .inspect_err(|err| {
                        log::warn!("could not refresh after a refused mutation: {err}")
                    })
                    .ok();
                (Err(refused.into()), snapshot)
            }
        }
    }

    pub(crate) fn push_and_publish(
        &self,
        path: &str,
        names: &[String],
        remote: &str,
    ) -> HostResult<MutationOutcome> {
        self.mutate(path, |backend, path| {
            backend.push_bookmarks(path, names, Some(remote))
        })
    }
}

/// `JIJI_MOCK_FORGE`, in a `headless` build over the mock backend: GitHub
/// as the tests capture it stands behind the mock repository, so a
/// scripted run can draw Publish with pull requests on it. Nothing is
/// looked up and nothing is reached, as with `JIJI_OFFLINE`. `1` is the
/// mock stack's two pull requests as a plain chain, `stack` the same two
/// linked as a GitHub stack, `stray` the lower one closed as merged
/// without having landed, `others` the plain chain with two pull requests
/// by other people on it (one on each of its branches), `takeover` the
/// plain chain with a teammate's pull request on its top whose branch the
/// mock repository has on its remote, so that it can be taken over, and
/// one from a fork, which cannot.
#[cfg(all(feature = "headless", not(test)))]
fn mock_forge() -> Option<Box<dyn Forge>> {
    use crate::testing::forge::Fixture;
    use jiji_forge::{ChecksRollup, ReviewDecision};
    if std::env::var("JIJI_MOCK_BACKEND").as_deref() != Ok("1") {
        return None;
    }
    let fixture = Fixture::mock_stack();
    match std::env::var("JIJI_MOCK_FORGE").ok()?.as_str() {
        "1" | "ready" => {}
        "waiting" => {
            fixture.pull(41, |pull| pull.summary.checks = ChecksRollup::Pending);
            fixture.pull(42, |pull| {
                pull.summary.review = ReviewDecision::ReviewRequired
            });
        }
        "failing" => {
            fixture.pull(41, |pull| pull.summary.checks = ChecksRollup::Failing);
            fixture.pull(42, |pull| {
                pull.summary.review = ReviewDecision::ChangesRequested;
                pull.summary.is_draft = true;
            });
        }
        "stack" => {
            fixture.link_stack(&[41, 42]);
        }
        "stray" => {
            fixture.pull(41, |pull| {
                pull.summary.base_branch = "diff-virtualization".into();
                pull.merged_as("8b19f3c2");
            });
            fixture.pull(42, |pull| pull.summary.base_branch = "main".into());
        }
        "others" => {
            use crate::testing::forge::open_pr;
            for (number, head, base, commit, title, author) in [
                (
                    50,
                    "sticky-header-shadow",
                    "diff-model",
                    "0ddba11c",
                    "Shadow under the sticky header",
                    "kim",
                ),
                (
                    51,
                    "virtual-scroll-bench",
                    "diff-virtualization",
                    "5ca1ab1e",
                    "Benchmark for the virtualized diff",
                    "sam",
                ),
            ] {
                let mut theirs = open_pr(number, head, base, commit, title);
                theirs.summary.author = Some(author.into());
                fixture.github().prs.push(theirs);
            }
        }
        "takeover" => {
            use crate::testing::forge::open_pr;
            let mut theirs = open_pr(
                52,
                "alice/palette-icons",
                "diff-virtualization",
                &jiji_core::mock::teammate_commit("yqosuwnv"),
                "Icon set for the palette rows",
            );
            theirs.summary.author = Some("alice".into());
            let mut from_a_fork = open_pr(
                53,
                "sticky-header-shadow",
                "diff-model",
                "0ddba11c",
                "Shadow under the sticky header",
            );
            from_a_fork.summary.author = Some("kim".into());
            from_a_fork.summary.head_owner = Some("kim".into());
            fixture.github().prs.extend([theirs, from_a_fork]);
        }
        _ => return None,
    }
    Some(fixture.boxed())
}

#[cfg(not(all(feature = "headless", not(test))))]
fn mock_forge() -> Option<Box<dyn Forge>> {
    None
}

/// `ready`, `waiting` and `failing` publish the mock stack before the run
/// opens it, so its branches are where GitHub has them and the stack can
/// land: all clear, waiting on checks and a review, or held by failing
/// checks, requested changes and a draft.
#[cfg(all(feature = "headless", not(test)))]
fn mock_forge_pushed(backend: &dyn RepoBackend) {
    let pushed = matches!(
        std::env::var("JIJI_MOCK_FORGE").as_deref(),
        Ok("ready" | "waiting" | "failing")
    );
    let Some(open) = std::env::var_os("JIJI_OPEN").filter(|_| pushed) else {
        return;
    };
    let names = ["diff-model".to_owned(), "diff-virtualization".to_owned()];
    for path in std::env::split_paths(&open) {
        let _ = backend.push_bookmarks(&path, &names, Some("origin"));
    }
}

#[cfg(not(all(feature = "headless", not(test))))]
fn mock_forge_pushed(_: &dyn RepoBackend) {}

/// jj works from anywhere inside a workspace, so opening does too: a
/// subfolder or file opens its enclosing repo. A path that no longer exists
/// passes through untouched, so a stale recent entry reports itself missing
/// instead of quietly opening whichever repo encloses where it used to be.
pub(crate) fn resolve_open_path(path: &str) -> String {
    let Ok(requested) = Path::new(path).canonicalize() else {
        return path.to_owned();
    };
    match jiji_core::backend::enclosing_repo_root(&requested) {
        Some(root) => root.to_string_lossy().into_owned(),
        None => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("jiji-host-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    fn display(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn opening_inside_a_repo_opens_its_root() {
        let root = scratch("open-root");
        std::fs::create_dir(root.join(".jj")).unwrap();
        let nested = root.join("src/lib");
        std::fs::create_dir_all(&nested).unwrap();
        let file = nested.join("api.ts");
        std::fs::write(&file, "").unwrap();

        assert_eq!(resolve_open_path(&display(&root)), display(&root));
        assert_eq!(resolve_open_path(&display(&nested)), display(&root));
        assert_eq!(resolve_open_path(&display(&file)), display(&root));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn paths_outside_any_repo_or_missing_pass_through() {
        let root = scratch("open-plain");
        let plain = root.join("plain");
        std::fs::create_dir(&plain).unwrap();
        assert_eq!(resolve_open_path(&display(&plain)), display(&plain));

        // A deleted repo that sat inside another one must not open the
        // outer repo in its place.
        std::fs::create_dir(root.join(".jj")).unwrap();
        let gone = root.join("deleted-repo");
        assert_eq!(resolve_open_path(&display(&gone)), display(&gone));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn publishing_reads_full_stacks_without_changing_the_graph_lens() {
        let dir = scratch("workflow");
        std::fs::create_dir(dir.join(".jj")).unwrap();
        let (host, _events) = Host::with_backend(
            Box::new(MockBackend::default()),
            Box::new(forge::Offline),
            dir.clone(),
        );
        let full = host.open_repo(&display(&dir)).unwrap();
        let path = full.repo_path.clone();
        let filtered = host.set_snapshot_view(&path, SnapshotView::Trunk).unwrap();
        assert_eq!(filtered.view, SnapshotView::Trunk);
        let workflow = host.workflow_snapshot(&path).unwrap();
        assert_eq!(workflow.nodes, full.nodes);
        assert_eq!(host.snapshot_for(&path).unwrap().view, SnapshotView::Trunk);
        assert!(host.workflow_snapshot("/closed/repo").is_err());
        host.close_repo(&path);
        assert!(host.snapshot_for(&path).is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A mutation's own sync can record an operation before the mutation
    /// is refused (a file saved since the last look), and something else
    /// may have changed the repository meanwhile. The refusal is told
    /// over the repository as it now is: the session holds a fresh
    /// snapshot, every surface is sent it, and the caller is handed it
    /// with the refusal.
    #[test]
    fn a_refused_mutation_publishes_a_fresh_snapshot_too() {
        let dir = scratch("refused");
        std::fs::create_dir(dir.join(".jj")).unwrap();
        let (host, mut events) = Host::with_backend(
            Box::new(MockBackend::default()),
            Box::new(forge::Offline),
            dir.clone(),
        );
        let opened = host.open_repo(&display(&dir)).unwrap();
        let path = opened.repo_path.clone();
        let published = |events: &mut UnboundedReceiver<HostEvent>| {
            let mut latest = None;
            while let Ok(event) = events.try_recv() {
                if let HostEvent::Snapshot(snapshot) = event {
                    latest = Some(snapshot);
                }
            }
            latest
        };
        published(&mut events);

        // The repository moves on behind the session's back, as a jj
        // command in a terminal moves it.
        host.backend()
            .describe(Path::new(&path), &opened.working_copy, "Described elsewhere")
            .unwrap();
        // A mutation that is refused: the change does not exist.
        let (refused, shown) = host.mutate_and_show(&path, |backend, path| {
            backend.edit_change(path, "nosuchchange")
        });
        assert_eq!(refused.unwrap_err().code, "change_missing");

        let fresh = host.snapshot_for(&path).unwrap();
        let described = |snapshot: &RepoSnapshot| {
            let node = snapshot.nodes.iter().find(|n| n.id == opened.working_copy);
            node.unwrap().description.clone()
        };
        assert_eq!(described(&fresh), "Described elsewhere");
        assert!(Arc::ptr_eq(&fresh, &shown.expect("the refusal comes with the snapshot")));
        let sent = published(&mut events).expect("the snapshot is published");
        assert!(Arc::ptr_eq(&fresh, &sent));

        // The plain form refreshes the same way.
        host.backend()
            .describe(Path::new(&path), &opened.working_copy, "And again")
            .unwrap();
        assert!(host
            .mutate(&path, |backend, path| backend.edit_change(path, "nosuchchange"))
            .is_err());
        assert_eq!(described(&host.snapshot_for(&path).unwrap()), "And again");
        let _ = std::fs::remove_dir_all(dir);
    }

    fn git(at: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(at)
            .args(args)
            .output()
            .expect("git runs");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    /// A real repository with a branch published and trunk moved on since,
    /// and the tray's merge of trunk into the branch made, the bookmark
    /// with it:
    ///
    /// ```text
    /// base ── a1 ── a2 (feature-x@origin, pull request #7) ── merge (feature-x)
    ///    └── release (main) ──────────────────────────────────┘
    /// ```
    ///
    /// The remote it names is GitHub's, so that the app takes it for one;
    /// its pushes go to a bare repository beside it. Planning only reads,
    /// so nothing is ever asked of the remote it names.
    struct MergedBranch {
        dir: PathBuf,
        repo: String,
        bare_url: String,
        backend: jiji_core::JjBackend,
        a1: String,
        a2: String,
        merge: String,
        /// The commit of `a2`: the head pull request #7 has.
        published: String,
    }

    impl MergedBranch {
        const GITHUB: &'static str = "https://github.com/jiji-mock/workbench.git";

        /// `config` is added to the repository's jj config.
        fn new(name: &str, config: &str) -> Self {
            use jiji_core::snapshot::NewMergeRequest;

            let dir = crate::testing::scratch(name);
            let repo = crate::testing::jj_repo(&dir, "repo");
            let root = Path::new(&repo);
            // A push refuses a commit with no author.
            let user = "[user]\nname = \"Test\"\nemail = \"test@example.com\"\n";
            std::fs::write(root.join(".jj/repo/config.toml"), format!("{user}{config}")).unwrap();
            let bare = dir.join("origin.git");
            std::fs::create_dir(&bare).unwrap();
            git(&bare, &["init", "--bare", "--quiet"]);
            git(root, &["remote", "add", "origin", Self::GITHUB]);
            let branch = Self {
                bare_url: bare.to_str().unwrap().to_owned(),
                backend: jiji_core::JjBackend::default(),
                repo: repo.clone(),
                dir,
                a1: String::new(),
                a2: String::new(),
                merge: String::new(),
                published: String::new(),
            };
            let backend = &branch.backend;
            let change = |on: Option<&str>, file: &str, title: &str| {
                if let Some(on) = on {
                    backend.new_change(root, on).unwrap();
                }
                std::fs::write(root.join(file), title).unwrap();
                let id = backend.refresh(root).unwrap().working_copy;
                backend.describe(root, &id, title).unwrap();
                id
            };
            let base = change(None, "base.txt", "base");
            backend.create_bookmark(root, "main", &base).unwrap();
            branch.push("main");
            let a1 = change(Some(&base), "importer.txt", "Add the importer");
            let a2 = change(Some(&a1), "dates.txt", "Parse dates in the importer");
            backend.create_bookmark(root, "feature-x", &a2).unwrap();
            branch.push("feature-x");
            let release = change(Some(&base), "release.txt", "release: cut 1.4");
            backend.move_bookmark(root, "main", &release).unwrap();
            branch.push("main");
            backend.new_change(root, &a2).unwrap();
            let published = branch.commit_of(&a2);
            // The tray's merge: trunk into the branch, the bookmark with it.
            let parents = [a2.clone(), release];
            let merge = backend
                .new_merge_change(
                    root,
                    &NewMergeRequest {
                        parents: &parents,
                        description: "Merge branch 'main' into feature-x",
                        move_bookmarks: &["feature-x".to_owned()],
                        working_copy: None,
                    },
                )
                .unwrap()
                .target_change
                .unwrap();
            Self {
                a1,
                a2,
                merge,
                published,
                ..branch
            }
        }

        fn root(&self) -> &Path {
            Path::new(&self.repo)
        }

        fn push(&self, name: &str) {
            let root = self.root();
            git(root, &["remote", "set-url", "origin", &self.bare_url]);
            let pushed = self
                .backend
                .push_bookmarks(root, &[name.to_owned()], Some("origin"));
            git(root, &["remote", "set-url", "origin", Self::GITHUB]);
            pushed.unwrap();
        }

        fn commit_of(&self, change: &str) -> String {
            let snapshot = self.backend.refresh(self.root()).unwrap();
            let node = snapshot.nodes.iter().find(|n| n.id == change).unwrap();
            node.commit_id.clone()
        }

        /// GitHub with pull request #7 open for the branch as it was
        /// published, and the repository open in a host over it.
        fn host(&self) -> (crate::testing::forge::Fixture, Arc<Host>, String) {
            use crate::testing::forge::{open_pr, Fixture};

            let fixture = Fixture::new();
            fixture.github().prs = vec![open_pr(
                7,
                "feature-x",
                "main",
                &self.published,
                "Add the importer",
            )];
            let (host, _events) = Host::with_backend(
                Box::new(jiji_core::JjBackend::default()),
                fixture.boxed(),
                self.dir.join("data"),
            );
            let path = host.open_repo(&self.repo).unwrap().repo_path.clone();
            (fixture, host, path)
        }
    }

    /// A published branch after trunk was merged into it and the bookmark
    /// moved onto the merge: what Publish and Land plan for it.
    ///
    /// Publish pushes the merge with the commits it shares its segment
    /// with, and leaves the pull request's title alone. Land waits for
    /// that push; then it lands the pull request with the merge as its
    /// head and clears the merge away with the rest of what landed. The
    /// merge is never something to rebase: the one change moved onto
    /// trunk is the working copy that sat on it.
    #[test]
    fn a_branch_with_trunk_merged_into_it_is_published_and_landed_with_the_merge() {
        use jiji_forge::{LandAction, SubmitAction, SubmitHead};

        let branch = MergedBranch::new("merge-on-top-plans", "");
        let (a1, a2, merge) = (branch.a1.clone(), branch.a2.clone(), branch.merge.clone());
        let (fixture, host, path) = branch.host();
        let working_copy = host.snapshot_for(&path).unwrap().working_copy.clone();
        let push = |name: &str| branch.push(name);
        let commit_of = |change: &str| branch.commit_of(change);
        let dir = branch.dir.clone();

        let head = SubmitHead::Bookmark {
            name: "feature-x".into(),
        };

        // Publish: one segment, the merge on top of the two commits, and
        // one thing to do. The pull request is not retitled after the
        // merge: its title is the bottom change's.
        let publish = host.submit_plan(&path, &head, None).unwrap();
        assert_eq!(publish.segments.len(), 1);
        let segment = &publish.segments[0];
        assert_eq!(segment.change_ids, [a1.clone(), a2.clone(), merge.clone()]);
        assert_eq!(segment.title, "Add the importer");
        assert_eq!(segment.pr.as_ref().map(|pr| pr.number), Some(7));
        assert_eq!(
            publish.actions,
            [SubmitAction::Push {
                bookmark: "feature-x".into(),
                create: false
            }]
        );
        assert!(publish.blockers.is_empty(), "{:?}", publish.blockers);
        assert!(publish.warnings.is_empty(), "{:?}", publish.warnings);

        // Land, while the merge is only here: it waits for the push, and
        // offers nothing meanwhile.
        let land = host.land_plan(&path, "feature-x", None).unwrap();
        assert!(land.actions.is_empty(), "{:?}", land.actions);
        assert_eq!(land.blockers.len(), 1, "{:?}", land.blockers);
        assert!(
            land.blockers[0].message.contains("publish the stack first"),
            "{:?}",
            land.blockers
        );

        // Pushed, as Bookmarks → Push or Publish pushes it: GitHub's pull
        // request has the merge as its head.
        push("feature-x");
        let merged = commit_of(&merge);
        fixture.pull(7, |pull| pull.summary.head_commit = merged.clone());
        host.refresh_snapshot(&path).unwrap();
        assert!(host.submit_plan(&path, &head, None).unwrap().actions.is_empty());

        let land = host.land_plan(&path, "feature-x", None).unwrap();
        assert!(land.blockers.is_empty(), "{:?}", land.blockers);
        let merges: Vec<(u64, &str)> = land
            .actions
            .iter()
            .filter_map(|action| match action {
                LandAction::MergePr {
                    number,
                    expected_head,
                    ..
                } => Some((*number, expected_head.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(merges, [(7, merged.as_str())]);
        // The merge lands with its branch, and goes with what landed.
        let cleared: Vec<&Vec<String>> = land
            .actions
            .iter()
            .filter_map(|action| match action {
                LandAction::AbandonLanded { change_ids, .. } => Some(change_ids),
                _ => None,
            })
            .collect();
        assert_eq!(cleared, [&vec![merge.clone(), a2.clone(), a1.clone()]]);
        // Nothing rebases it: what moves onto trunk is the empty working
        // copy that sat on it, off the merge.
        let rebased: Vec<(&str, &[String])> = land
            .actions
            .iter()
            .filter_map(|action| match action {
                LandAction::RebaseOntoTrunk {
                    root_change, off, ..
                } => Some((root_change.as_str(), off.as_slice())),
                _ => None,
            })
            .collect();
        assert_eq!(rebased, [(working_copy.as_str(), [merged.clone()].as_slice())]);
        // Planning only read.
        assert_eq!(fixture.take_asked(), Vec::<String>::new());
        host.close_repo(&path);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The same merge where the branch's pushed commits are settled: the
    /// user's `immutable_heads()` takes in every remote bookmark, the
    /// setup the issue was written from. The merge is then all there is
    /// under the bookmark, and it changes nothing itself, so Publish
    /// skips it and Land cannot go on. Neither plans anything, as before.
    /// What they say is what is the case and how the merge reaches the
    /// branch: by Push in Bookmarks. The pull request holds the branch's
    /// commits; nothing tells the user to close it or to abandon the
    /// merge.
    #[test]
    fn a_merge_alone_on_settled_commits_is_sent_to_push_by_publish_and_land() {
        use jiji_forge::SubmitHead;

        let settled = "[revset-aliases]\n\"immutable_heads()\" = \
                       \"builtin_immutable_heads() | remote_bookmarks()\"\n";
        let branch = MergedBranch::new("merge-on-settled-plans", settled);
        let (fixture, host, path) = branch.host();
        let head = SubmitHead::Bookmark {
            name: "feature-x".into(),
        };

        let publish = host.submit_plan(&path, &head, None).unwrap();
        assert_eq!(publish.segments.len(), 1);
        assert_eq!(publish.segments[0].change_ids, [branch.merge.as_str()]);
        assert!(publish.actions.is_empty(), "{:?}", publish.actions);
        assert!(publish.blockers.is_empty(), "{:?}", publish.blockers);
        assert_eq!(
            publish.warnings,
            ["the merge under \u{201c}feature-x\u{201d} changes nothing itself, and Publish \
              does not push it; push \u{201c}feature-x\u{201d} from Bookmarks (jj git push -b \
              feature-x) to put it on the branch"]
        );

        let land = host.land_plan(&path, "feature-x", None).unwrap();
        assert!(land.actions.is_empty(), "{:?}", land.actions);
        let said: Vec<&str> = land.blockers.iter().map(|b| b.message.as_str()).collect();
        assert_eq!(
            said,
            ["\u{201c}feature-x\u{201d} and its GitHub branch differ, and Publish does not \
              push the merge under it, which changes nothing itself. Push \
              \u{201c}feature-x\u{201d} from Bookmarks (jj git push -b feature-x) to put the \
              merge on #7's branch, then land"]
        );
        // Planning only read.
        assert_eq!(fixture.take_asked(), Vec::<String>::new());
        host.close_repo(&path);
        let _ = std::fs::remove_dir_all(&branch.dir);
    }

    #[test]
    fn an_unchanged_republish_keeps_the_same_allocation() {
        let dir = scratch("settle");
        std::fs::create_dir(dir.join(".jj")).unwrap();
        let (host, _events) = Host::with_backend(
            Box::new(MockBackend::default()),
            Box::new(forge::Offline),
            dir.clone(),
        );
        let first = host.open_repo(&display(&dir)).unwrap();
        let again = host.refresh_snapshot(&first.repo_path).unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        let _ = std::fs::remove_dir_all(dir);
    }
}
