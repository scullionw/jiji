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
pub mod command;
pub mod describe;
pub mod forge;
pub mod integrations;
pub mod license;
pub mod remote;
pub mod update;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use futures::channel::mpsc::{unbounded, UnboundedReceiver, UnboundedSender};
use jiji_core::snapshot::{MutationOutcome, SnapshotView};
use jiji_core::{BackendError, JjBackend, MockBackend, RepoBackend, RepoSnapshot, RepoWatcher};
use jiji_forge::{AutoLandStatus, MutationLock};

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
    /// The workspace required for Undo or Redo.
    pub workspace: Option<String>,
}

impl CommandError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            path: None,
            workspace: None,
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
        match err {
            BackendError::GitRepoWithoutJj(root) => command.path = Some(root),
            BackendError::OtherWorkspace { workspace, .. } => command.workspace = Some(workspace),
            _ => {}
        }
        command
    }
}

impl From<jiji_forge::ForgeError> for CommandError {
    fn from(err: jiji_forge::ForgeError) -> Self {
        // A scope or policy refusal must not sign the user out.
        let code = match err {
            jiji_forge::ForgeError::Forbidden(_) => "forbidden",
            _ => err.code(),
        };
        Self::new(code, err.to_string())
    }
}

pub type HostResult<T> = Result<T, CommandError>;

/// What the host tells the interface without being asked.
pub enum HostEvent {
    /// A repo's snapshot changed (a mutation, a watcher tick, a re-sync).
    Snapshot(Arc<RepoSnapshot>),
    /// The auto-land records changed; carries every status the host knows.
    AutoLand(Vec<AutoLandStatus>),
    AutoLandError(String, CommandError),
}

enum Reload {
    Watcher,
    Command,
    View(Weak<()>),
    Expand(Weak<()>),
}

/// One open repo (one tab): its latest snapshot, the view lens its
/// snapshots render, and the watcher that keeps it fresh while other tabs
/// own the screen.
struct RepoSession {
    snapshot: Arc<RepoSnapshot>,
    view_request: Arc<()>,
    history_extra: usize,
    /// Held for its lifetime only: dropping the session stops the watcher.
    _watcher: Option<RepoWatcher>,
}

pub struct Host {
    backend: Box<dyn RepoBackend>,
    /// One Metro checkout per window. Keep its settings and caches
    /// separate from the user's repositories for the whole session.
    demo: OnceLock<(PathBuf, Box<JjBackend>)>,
    pub remote: jiji_core::remote::Hub,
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
            demo: OnceLock::new(),
            remote: Default::default(),
            sessions: Mutex::new(HashMap::new()),
            events,
            forge: ForgeState::new(forge),
            autoland: AutoLandHost::new(),
            data_dir,
            this: this.clone(),
        });
        (host, receiver)
    }

    pub fn backend(&self) -> &dyn RepoBackend {
        self.backend.as_ref()
    }

    pub fn create_demo(&self) -> Result<jiji_core::jj::DemoRepo, BackendError> {
        let demo = jiji_core::jj::DemoRepo::create()?;
        let backend = JjBackend::with_user_config(jiji_core::UserConfigSource::None);
        self.demo
            .set((demo.path().to_owned(), Box::new(backend)))
            .map_err(|_| BackendError::MutationFailed("Metro is already open".into()))?;
        Ok(demo)
    }

    pub fn backend_for(&self, path: impl AsRef<Path>) -> &dyn RepoBackend {
        if let Some((root, backend)) = self.demo.get() {
            if root == path.as_ref() {
                return backend.as_ref();
            }
        }
        if path
            .as_ref()
            .to_str()
            .is_some_and(jiji_core::remote::is_remote)
        {
            &self.remote
        } else {
            self.backend.as_ref()
        }
    }

    pub(crate) fn poll_remote(&self, path: &str) -> HostResult<()> {
        self.require_open(path)?;
        self.reload(path, Reload::Watcher, |view, extra| {
            self.remote
                .graph_snapshot(Path::new(path), Some(view), extra, true)
        })
        .map(|_| ())
    }

    pub(crate) fn autoland_path(&self) -> PathBuf {
        self.data_dir.join(jiji_forge::prefs::AUTOLAND)
    }

    pub(crate) fn emit(&self, event: HostEvent) {
        // The receiver only goes away with the app.
        let _ = self.events.unbounded_send(event);
    }

    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, RepoSession>> {
        self.sessions.lock().expect("repo sessions lock poisoned")
    }

    /// Read outside the sessions lock. If another command published first,
    /// retry against its view, so an old read cannot overwrite a filter
    /// change or a newer operation. Queue each event in publication order.
    fn reload(
        &self,
        path: &str,
        cause: Reload,
        mut read: impl FnMut(&SnapshotView, usize) -> Result<RepoSnapshot, BackendError>,
    ) -> HostResult<Arc<RepoSnapshot>> {
        let foreground = !matches!(cause, Reload::Watcher);
        let mut previous = self
            .sessions()
            .get(path)
            .map(|s| (s.snapshot.clone(), s.history_extra));
        loop {
            let (view, extra) = previous
                .as_ref()
                .map_or((&SnapshotView::Workstreams, 0), |(s, n)| (&s.view, *n));
            let requested = match cause {
                Reload::View(_) => 0,
                Reload::Expand(_) => extra.saturating_add(1000),
                _ => extra,
            };
            let (snapshot, requested) = match read(view, requested) {
                // A bookmark in an active lens can disappear during a write.
                // Only a new, explicit view selection should report it as invalid.
                Err(BackendError::RevsetInvalid(err))
                    if !matches!(cause, Reload::View(_)) && *view != SnapshotView::Workstreams =>
                {
                    log::warn!("Graph view is no longer available, showing Workstreams: {err}");
                    let snapshot = self.backend_for(path).graph_snapshot(
                        Path::new(path),
                        Some(&SnapshotView::Workstreams),
                        0,
                        false,
                    )?;
                    (snapshot, 0)
                }
                result => (result?, requested),
            };
            let mut sessions = self.sessions();
            // A newer selection invalidates even a read that saw the same
            // snapshot, for example switching back to the original view.
            if matches!(&cause, Reload::View(ticket) | Reload::Expand(ticket) if ticket.strong_count() == 0)
            {
                return Ok(Arc::new(snapshot));
            }
            let shared = match sessions.get_mut(path) {
                Some(session) => {
                    if previous.as_ref().is_none_or(|(old, n)| {
                        !Arc::ptr_eq(old, &session.snapshot) || *n != session.history_extra
                    }) {
                        previous = Some((session.snapshot.clone(), session.history_extra));
                        continue;
                    }
                    session.history_extra = requested;
                    if *session.snapshot != snapshot {
                        session.snapshot = Arc::new(snapshot);
                    } else if !foreground {
                        return Ok(session.snapshot.clone());
                    }
                    session.snapshot.clone()
                }
                // Foreground writes still report their outcome after a
                // tab closes. A trailing watcher tick stays silent.
                None if foreground => Arc::new(snapshot),
                None => return Ok(Arc::new(snapshot)),
            };
            self.emit(HostEvent::Snapshot(shared.clone()));
            return Ok(shared);
        }
    }

    /// A mutation already synced the working copy and Git state.
    pub(crate) fn load_and_publish(&self, path: &str) -> HostResult<Arc<RepoSnapshot>> {
        self.reload(path, Reload::Command, |view, extra| {
            self.backend_for(path)
                .graph_snapshot(Path::new(path), Some(view), extra, false)
        })
    }

    /// Watch the repo so edits, CLI commands, and git ref moves refresh the
    /// snapshot without ⌘R — for background tabs too. Failing to watch only
    /// loses the automation, so it logs instead of failing the open.
    fn start_watcher(&self, path: &str) -> Option<RepoWatcher> {
        // A native watcher can wake GPUI's single-threaded test scheduler
        // from a different thread. Tests drive auto_refresh directly.
        if cfg!(test) || jiji_core::remote::is_remote(path) {
            return None;
        }
        let host = self.this.clone();
        let repo_path = path.to_owned();
        self.backend_for(path)
            .watch(
                Path::new(path),
                Box::new(move |head| {
                    if let Some(host) = host.upgrade() {
                        host.auto_refresh(&repo_path, head);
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
    fn auto_refresh(&self, path: &str, head: Option<String>) {
        let Some(previous) = self.snapshot_for(path) else {
            return;
        };
        if head.is_some_and(|id| previous.operations.first().is_some_and(|op| op.id == id)) {
            return;
        }
        if let Err(err) = self.reload(path, Reload::Watcher, |view, extra| {
            self.backend_for(path)
                .graph_snapshot(Path::new(path), Some(view), extra, true)
        }) {
            log::warn!("auto-refresh failed: {err}");
        }
    }

    /// Open a repo — or re-sync one that is already open (the session
    /// keeps its chosen view lens). A fresh repo starts on the default lens
    /// and gets its own watcher.
    #[cfg(test)]
    pub fn open_repo(&self, path: &str) -> HostResult<Arc<RepoSnapshot>> {
        self.open_repo_with(path, None)
    }

    /// The picker and dropped files have already resolved their checkout.
    /// A saved root must never rediscover a parent if the workspace vanished.
    pub fn open_repo_with(
        &self,
        path: &str,
        view: Option<&SnapshotView>,
    ) -> HostResult<Arc<RepoSnapshot>> {
        if self.snapshot_for(path).is_some() {
            return self.refresh_snapshot(path);
        }
        let backend = self.backend_for(path);
        let root = Path::new(path);
        let result = match backend.graph_snapshot(root, view, 0, true) {
            // A saved query may reference a bookmark that has disappeared.
            Err(BackendError::RevsetInvalid(_)) if view.is_some() => {
                backend.graph_snapshot(root, None, 0, false)
            }
            result => result,
        };
        // Backend validation can offer setup in an enclosing Git repo.
        // Only offer it for the requested checkout itself.
        let snapshot = match result {
            Err(BackendError::GitRepoWithoutJj(git)) if Path::new(&git) != root => {
                return Err(BackendError::NotAJjRepo(path.to_owned()).into());
            }
            result => Arc::new(result?),
        };
        // A symlink can resolve to a tab already open under a chosen view.
        let canonical = &snapshot.repo_path;
        if self.snapshot_for(canonical).is_some() {
            return self.refresh_snapshot(canonical);
        }
        let watcher = self.start_watcher(canonical);
        let mut sessions = self.sessions();
        if sessions.contains_key(canonical) {
            drop(sessions);
            return self.refresh_snapshot(canonical);
        }
        sessions.insert(
            canonical.clone(),
            RepoSession {
                snapshot: snapshot.clone(),
                view_request: Arc::new(()),
                history_extra: 0,
                _watcher: watcher,
            },
        );
        // The opener delivers the first snapshot with its in-flight diff.
        // A separate event can get there first on a restored tab (which
        // already has a path) and start the same read twice.
        Ok(snapshot)
    }

    /// Initialize only the exact Git root named in the confirmation.
    /// The checkout could have moved while the prompt was open.
    pub fn init_jj_repo(&self, path: &str) -> HostResult<String> {
        self.backend.init_colocated(Path::new(path))?;
        Ok(path.to_owned())
    }

    /// Close a repo's session (its tab closed): the watcher stops and the
    /// cached snapshot drops. A live auto-land job pinned to this repo is
    /// detached first — its record survives as interrupted, so reopening
    /// the repo offers Resume.
    pub fn close_repo(&self, repo_path: &str) {
        self.autoland.detach_for(repo_path);
        self.remote.remove(repo_path);
        // Drop the native watcher outside the sessions lock.
        let session = self.sessions().remove(repo_path);
        drop(session);
    }

    /// Bring the repo up to date like running a jj command would (snapshot
    /// working-copy edits, import externally-moved git state), then publish.
    pub fn refresh_snapshot(&self, repo_path: &str) -> HostResult<Arc<RepoSnapshot>> {
        self.require_open(repo_path)?;
        self.reload(repo_path, Reload::Command, |view, extra| {
            self.backend_for(repo_path).graph_snapshot(
                Path::new(repo_path),
                Some(view),
                extra,
                true,
            )
        })
    }

    /// Record the choice before dispatching work. Only this session holds
    /// the strong reference, so closing the tab cancels pending reads too.
    pub fn request_view(&self, path: &str) -> Weak<()> {
        let mut sessions = self.sessions();
        let Some(session) = sessions.get_mut(path) else {
            return Weak::new();
        };
        session.view_request = Arc::new(());
        Arc::downgrade(&session.view_request)
    }

    /// Switch the view lens snapshots render. A custom revset that fails
    /// to parse or resolve refuses with `revset_invalid` and leaves both
    /// the stored view and the published snapshot untouched.
    pub fn set_snapshot_view(
        &self,
        repo_path: &str,
        view: SnapshotView,
        ticket: Weak<()>,
    ) -> HostResult<Arc<RepoSnapshot>> {
        self.require_open(repo_path)?;
        self.reload(repo_path, Reload::View(ticket), |_, _| {
            self.backend_for(repo_path)
                .refresh_with(Path::new(repo_path), &view)
        })
    }

    pub fn expand_history(&self, path: &str, ticket: Weak<()>) -> HostResult<Arc<RepoSnapshot>> {
        self.require_open(path)?;
        self.reload(path, Reload::Expand(ticket), |view, extra| {
            self.backend_for(path)
                .graph_snapshot(Path::new(path), Some(view), extra, false)
        })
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
        if snapshot.view.includes_all_workstreams() {
            Ok(snapshot)
        } else {
            self.backend_for(path).open(Path::new(path)).map(Arc::new)
        }
    }

    /// Refuse repo-scoped work on a repo that is not open: a command
    /// arriving for a closed tab is a routing bug, and refusing keeps it
    /// visible.
    pub(crate) fn require_open(&self, path: &str) -> HostResult<Arc<RepoSnapshot>> {
        self.snapshot_for(path)
            .ok_or_else(|| CommandError::new("no_repo_open", "This repository is not open"))
    }

    /// The first of `candidates` existing as a text file in the trunk
    /// tree — how forge planning reads the repo's PR template.
    pub(crate) fn trunk_text_file(
        &self,
        path: &str,
        candidates: &[String],
    ) -> Option<(String, String)> {
        self.backend_for(path)
            .trunk_text_file(Path::new(path), candidates)
            .unwrap_or_else(|err| {
                log::warn!("could not probe trunk for a PR template: {err}");
                None
            })
    }

    /// Serialize manual stack writes with CLI commands and watch rounds,
    /// including writes from another workspace of this repository.
    pub(crate) fn workflow_lock(&self, path: &str) -> HostResult<MutationLock> {
        let snapshot = self.require_open(path)?;
        if jiji_core::remote::is_remote(path) {
            return Err(CommandError::new(
                "ssh",
                "This action requires a local workspace.",
            ));
        }
        Ok(if snapshot.backend == "mock" {
            MutationLock::in_dir(&self.data_dir)?
        } else {
            MutationLock::acquire(Path::new(path))?
        })
    }

    /// The shape every write shares: run the backend mutation against its
    /// repo, refresh the snapshot (published to all surfaces), and return
    /// the operation breadcrumb. The path is pinned by the caller, so a
    /// mutation in flight when another tab takes the screen still lands in
    /// its own repo.
    pub fn mutate(
        &self,
        path: &str,
        action: impl FnOnce(&dyn RepoBackend, &Path) -> Result<MutationOutcome, BackendError>,
    ) -> HostResult<MutationOutcome> {
        let outcome = action(self.backend_for(path), Path::new(path))?;
        self.load_and_publish(path)?;
        Ok(outcome)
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
    if jiji_core::remote::is_remote(path) {
        return path.to_owned();
    }
    let Ok(requested) = jiji_core::canonicalize_path(path) else {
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

    use crate::testing::scratch;

    fn display(path: &Path) -> String {
        path.to_string_lossy().into_owned()
    }

    #[test]
    fn metro_works_with_a_broken_user_config_without_bypassing_it_for_other_repos() {
        let dir = scratch("demo-settings");
        let config = dir.join("broken.toml");
        std::fs::write(&config, "user.name = [").unwrap();
        let user = JjBackend::with_user_config(jiji_core::UserConfigSource::Paths(vec![config]));
        let (host, _events) =
            Host::with_backend(Box::new(user), Box::new(forge::Offline), dir.to_path_buf());
        let demo = host.create_demo().unwrap();
        let root = display(demo.path());
        let first = host.open_repo(&root).unwrap();
        host.mutate(&root, |backend, path| {
            backend.describe(path, &first.working_copy, "Update the timetable")
        })
        .unwrap();
        std::fs::write(demo.path().join("new.txt"), "new stop").unwrap();
        let before = host.snapshot_for(&root).unwrap();
        host.auto_refresh(&root, None);
        let after = host.snapshot_for(&root).unwrap();
        assert_ne!(before.operations[0].id, after.operations[0].id);
        host.close_repo(&root);
        host.open_repo(&root).unwrap();
        // Even another identical Metro fixture must use the normal backend.
        let other = jiji_core::jj::DemoRepo::create().unwrap();
        assert!(matches!(
            host.backend_for(other.path()).open(other.path()),
            Err(BackendError::ConfigInvalid(_))
        ));
    }

    #[test]
    fn only_subsequent_snapshots_arrive_as_events() {
        let dir = scratch("open-events");
        std::fs::create_dir(dir.join(".jj")).unwrap();
        let (host, mut events) = Host::with_backend(
            Box::new(MockBackend::default()),
            Box::new(forge::Offline),
            dir.to_path_buf(),
        );
        let first = host.open_repo(&display(&dir)).unwrap();
        assert!(events.try_recv().is_err());
        let next = host.refresh_snapshot(&first.repo_path).unwrap();
        let Ok(HostEvent::Snapshot(published)) = events.try_recv() else {
            panic!("the re-sync should publish its snapshot");
        };
        assert!(Arc::ptr_eq(&published, &next));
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
    }

    #[test]
    fn losing_a_bookmark_in_the_active_lens_does_not_fail_a_completed_write() {
        let dir = scratch("missing-view");
        let path = crate::testing::jj_repo(&dir, "workspace");
        let root = Path::new(&path);
        let backend = jiji_core::JjBackend::default();
        let id = backend.open(root).unwrap().working_copy;
        backend.create_bookmark(root, "temporary", &id).unwrap();
        std::fs::write(
            root.join(".jj/repo/config.toml"),
            "revsets.log = 'temporary'",
        )
        .unwrap();
        let (host, _events) = Host::with_backend(
            Box::new(backend),
            Box::new(forge::Offline),
            dir.to_path_buf(),
        );
        let snapshot = host.open_repo(&path).unwrap();
        assert_eq!(snapshot.view, SnapshotView::Configured);
        let path = &snapshot.repo_path;
        host.mutate(path, |backend, root| {
            backend.delete_bookmark(root, "temporary")
        })
        .unwrap();
        assert_eq!(
            host.snapshot_for(path).unwrap().view,
            SnapshotView::Workstreams
        );
        let error = host
            .set_snapshot_view(path, SnapshotView::Configured, host.request_view(path))
            .unwrap_err();
        assert_eq!(error.code, "revset_invalid");
        host.mutate(path, |backend, root| {
            backend.create_bookmark(root, "temporary", &id)
        })
        .unwrap();
        host.set_snapshot_view(path, SnapshotView::Configured, host.request_view(path))
            .unwrap();
        host.backend.delete_bookmark(root, "temporary").unwrap();
        host.auto_refresh(path, None);
        assert_eq!(
            host.snapshot_for(path).unwrap().view,
            SnapshotView::Workstreams
        );
    }

    #[test]
    fn expanding_history_survives_a_watcher_refresh_and_yields_to_a_lens_change() {
        let dir = scratch("history-window");
        std::fs::create_dir(dir.join(".jj")).unwrap();
        let (host, _) = Host::with_backend(
            Box::new(MockBackend::default()),
            Box::new(forge::Offline),
            dir.to_path_buf(),
        );
        let path = host.open_repo(&display(&dir)).unwrap().repo_path.clone();
        host.expand_history(&path, host.request_view(&path))
            .unwrap();
        host.reload(&path, Reload::Watcher, |view, extra| {
            assert_eq!(extra, 1000);
            host.backend.open_with(Path::new(&path), view)
        })
        .unwrap();
        let stale = host.request_view(&path);
        host.set_snapshot_view(&path, SnapshotView::Team, host.request_view(&path))
            .unwrap();
        host.expand_history(&path, stale).unwrap();
        assert_eq!(host.sessions()[&path].history_extra, 0);
        assert_eq!(host.snapshot_for(&path).unwrap().view, SnapshotView::Team);
    }

    #[test]
    fn publishing_reads_full_stacks_without_changing_the_graph_lens() {
        let dir = scratch("workflow");
        std::fs::create_dir(dir.join(".jj")).unwrap();
        let (host, _events) = Host::with_backend(
            Box::new(MockBackend::default()),
            Box::new(forge::Offline),
            dir.to_path_buf(),
        );
        let full = host.open_repo(&display(&dir)).unwrap();
        let path = full.repo_path.clone();
        // A watcher started on Workstreams finishes after a filter change.
        let mut attempts = 0;
        let filtered = host
            .reload(&path, Reload::Watcher, |view, _| {
                attempts += 1;
                let snapshot = host.backend.open_with(Path::new(&path), view)?;
                if attempts == 1 {
                    host.set_snapshot_view(&path, SnapshotView::Trunk, host.request_view(&path))
                        .unwrap();
                }
                Ok(snapshot)
            })
            .unwrap();
        assert_eq!(attempts, 2);
        assert_eq!(filtered.view, SnapshotView::Trunk);
        assert!(Arc::ptr_eq(&filtered, &host.snapshot_for(&path).unwrap()));
        // A slow All read finishes after the user re-selected Trunk.
        let pending = host.request_view(&path);
        host.reload(&path, Reload::View(pending.clone()), |_, _| {
            let all = host
                .backend
                .open_with(Path::new(&path), &SnapshotView::All)?;
            host.set_snapshot_view(&path, SnapshotView::Trunk, host.request_view(&path))
                .unwrap();
            Ok(all)
        })
        .unwrap();
        assert_eq!(pending.strong_count(), 0);
        assert!(Arc::ptr_eq(&filtered, &host.snapshot_for(&path).unwrap()));
        let workflow = host.workflow_snapshot(&path).unwrap();
        assert_eq!(workflow.nodes, full.nodes);
        assert_eq!(host.snapshot_for(&path).unwrap().view, SnapshotView::Trunk);
        assert!(host.workflow_snapshot("/closed/repo").is_err());
        host.close_repo(&path);
        assert!(host.snapshot_for(&path).is_none());
    }


    #[test]
    fn an_unchanged_republish_keeps_the_same_allocation() {
        let dir = scratch("settle");
        std::fs::create_dir(dir.join(".jj")).unwrap();
        let (host, _events) = Host::with_backend(
            Box::new(MockBackend::default()),
            Box::new(forge::Offline),
            dir.to_path_buf(),
        );
        let first = host.open_repo(&display(&dir)).unwrap();
        let again = host.refresh_snapshot(&first.repo_path).unwrap();
        assert!(Arc::ptr_eq(&first, &again));

        // An op-only echo is ignored. A file edit in the same burst must
        // still sync, even if no newer operation is visible yet.
        let path = &first.repo_path;
        host.backend
            .new_change(Path::new(path), &first.working_copy)
            .unwrap();
        host.auto_refresh(path, Some(first.operations[0].id.clone()));
        assert!(Arc::ptr_eq(&first, &host.snapshot_for(path).unwrap()));
        host.auto_refresh(path, None);
        assert_ne!(
            host.snapshot_for(path).unwrap().working_copy,
            first.working_copy
        );
    }
}
