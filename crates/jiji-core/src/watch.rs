//! Filesystem watching for auto-refresh.
//!
//! `RepoWatcher` watches one workspace for the three kinds of out-of-band
//! change a refresh must pick up: working-copy file edits, operations
//! written by another client (the jj CLI in a terminal), and Git ref or
//! remote changes. Events are classified and
//! debounced here. Distinguish operation-only bursts so callers can skip
//! work they already published without losing any file or Git ref edits.
//!
//! Filtering matters more than it looks: a `cargo build` writes thousands
//! of gitignored files, and Jiji's own refreshes rewrite working-copy state
//! under `.jj`. Without classification either would re-trigger refresh in a
//! storm (or, for `.jj`, a loop — though a converged refresh records no
//! operation, so even an unfiltered loop would settle after one echo).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use jj_lib::gitignore::GitIgnoreFile;
use jj_lib::repo_path::{RepoPath, RepoPathBuf};
use notify::{RecommendedWatcher, RecursiveMode, Watcher as _};

use crate::backend::BackendError;

/// Quiet period after the last relevant event before the callback fires;
/// long enough to coalesce an editor's save burst, short enough that the
/// working-copy diff still feels live.
const DEBOUNCE: Duration = Duration::from_millis(400);
/// A steady event stream (a long-running process writing un-ignored files)
/// must not starve refresh forever; fire at least this often.
const MAX_DELAY: Duration = Duration::from_secs(2);

/// Watches a workspace and fires a debounced callback on relevant changes.
/// Dropping it stops the watcher; an already-debouncing callback may fire
/// once more while the drop races the worker thread.
pub struct RepoWatcher {
    // Dropping the notify watcher closes its event channel, which ends the
    // detached debounce thread.
    _watcher: RecommendedWatcher,
}

impl RepoWatcher {
    /// Starts watching `workspace_root` (and the repo's op store, when
    /// `repo_path` lives outside the root — non-default workspaces).
    /// `base_ignores` are the same global/repo-level gitignores the
    /// working-copy snapshot uses; per-directory `.gitignore` files chain
    /// onto them on demand.
    pub(crate) fn start(
        workspace_root: &Path,
        repo_path: &Path,
        git_dirs: Option<(Option<&Path>, &Path)>,
        base_ignores: Arc<GitIgnoreFile>,
        on_change: Box<dyn Fn(bool) + Send + 'static>,
    ) -> Result<Self, BackendError> {
        let watch_err =
            |err: &notify::Error| BackendError::OpenFailed(format!("could not watch repo: {err}"));
        // FSEvents reports canonical paths (`/private/var/...` for `/var`
        // tmp dirs); canonicalize what we strip prefixes against.
        let root = workspace_root
            .canonicalize()
            .unwrap_or_else(|_| workspace_root.to_owned());
        let repo_dir = repo_path
            .canonicalize()
            .unwrap_or_else(|_| repo_path.to_owned());

        let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
        let mut watcher = notify::recommended_watcher(tx).map_err(|err| watch_err(&err))?;
        watcher
            .watch(&root, RecursiveMode::Recursive)
            .map_err(|err| watch_err(&err))?;
        if !repo_dir.starts_with(&root) {
            watcher
                .watch(&repo_dir, RecursiveMode::Recursive)
                .map_err(|err| watch_err(&err))?;
        }

        let mut filter = EventFilter::new(root, repo_dir, base_ignores);
        // A linked checkout has a .git file. Its HEAD is private to the
        // worktree, while loose and packed refs live in the shared Git dir.
        if let Some((private, common)) = git_dirs {
            let mut watch = |dir: &Path, parent: Option<&Path>| {
                let dir = dir
                    .canonicalize()
                    .map_err(|e| BackendError::OpenFailed(e.to_string()))?;
                if !dir.starts_with(&filter.root)
                    && !dir.starts_with(&filter.repo_dir)
                    && !parent.is_some_and(|p| dir.starts_with(p))
                {
                    watcher
                        .watch(&dir, RecursiveMode::Recursive)
                        .map_err(|e| watch_err(&e))?;
                }
                Ok::<_, BackendError>(dir)
            };
            let common = watch(common, None)?;
            if let Some(dir) = private {
                filter.git_private = watch(dir, Some(&common))?;
            }
            filter.git_common = common;
        }
        std::thread::Builder::new()
            .name("jiji-repo-watcher".into())
            .spawn(move || debounce_loop(&rx, &mut filter, on_change.as_ref(), MAX_DELAY))
            .map_err(|err| BackendError::OpenFailed(format!("could not watch repo: {err}")))?;
        Ok(Self { _watcher: watcher })
    }
}

/// Drains watcher events, fires `on_change` once per quiet period, and
/// exits when the watcher (the sender) is dropped.
fn debounce_loop(
    rx: &mpsc::Receiver<notify::Result<notify::Event>>,
    filter: &mut EventFilter,
    on_change: &(dyn Fn(bool) + Send),
    max_delay: Duration,
) {
    // (fire-at, latest-allowed-fire-at) while a change is pending.
    let mut pending: Option<(Instant, Instant)> = None;
    let mut dirty = Dirty::None;
    loop {
        let timeout = match pending {
            Some((at, cap)) => at.min(cap).saturating_duration_since(Instant::now()),
            None => Duration::from_secs(3600),
        };
        // recv_timeout(0) still returns the next queued event. A busy
        // repository can keep that queue nonempty past either deadline.
        if timeout.is_zero() {
            pending = None;
            on_change(dirty == Dirty::Operations);
            dirty = Dirty::None;
            continue;
        }
        let trigger = match rx.recv_timeout(timeout) {
            Ok(Ok(event)) => classify(&event, filter),
            Ok(Err(err)) => {
                // A lost or errored event means we cannot tell whether
                // something changed, including an ignore file.
                tracing::warn!("repo watcher event error: {err}");
                filter.ignore_chains.clear();
                Dirty::Files
            }
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        if trigger == Dirty::None {
            continue;
        }
        dirty = dirty.max(trigger);
        let now = Instant::now();
        let cap = pending.map_or(now + max_delay, |(_, cap)| cap);
        pending = Some((now + DEBOUNCE, cap));
    }
}

// The strongest signal wins across paths and events in the same burst.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Dirty {
    None,
    Operations,
    Files,
}

fn classify(event: &notify::Event, filter: &mut EventFilter) -> Dirty {
    if event.need_rescan() {
        filter.ignore_chains.clear();
        return Dirty::Files;
    }
    if matches!(event.kind, notify::EventKind::Access(_)) {
        return Dirty::None;
    }
    // A rename can report both paths. Even when the first needs a
    // refresh, the second can invalidate a cached .gitignore.
    let mut dirty = Dirty::None;
    for path in &event.paths {
        if filter.is_relevant(path) {
            dirty = dirty.max(if filter.is_op_head(path) {
                Dirty::Operations
            } else {
                Dirty::Files
            });
        }
    }
    dirty
}

/// Classifies one event path. Pure with respect to the filesystem except
/// for reading `.gitignore` files (cached until one of them changes).
struct EventFilter {
    root: PathBuf,
    repo_dir: PathBuf,
    git_private: PathBuf,
    git_common: PathBuf,
    base_ignores: Arc<GitIgnoreFile>,
    /// Chained ignores per directory (relative to the root), built lazily.
    ignore_chains: HashMap<PathBuf, Arc<GitIgnoreFile>>,
}

impl EventFilter {
    fn new(root: PathBuf, repo_dir: PathBuf, base_ignores: Arc<GitIgnoreFile>) -> Self {
        Self {
            git_private: root.join(".git"),
            git_common: root.join(".git"),
            root,
            repo_dir,
            base_ignores,
            ignore_chains: HashMap::new(),
        }
    }

    fn is_op_head(&self, path: &Path) -> bool {
        path.strip_prefix(&self.repo_dir)
            .is_ok_and(|rel| rel.starts_with("op_heads"))
    }

    fn is_relevant(&mut self, path: &Path) -> bool {
        if path
            .strip_prefix(&self.git_private)
            .is_ok_and(|rel| rel == Path::new("HEAD") || rel == Path::new("config.worktree"))
        {
            return true;
        }
        if let Ok(rel) = path.strip_prefix(&self.git_common) {
            return rel == Path::new("config")
                || rel == Path::new("packed-refs")
                || (rel.starts_with("refs")
                    // jj writes a GC pin per commit, even for a plain save.
                    && !rel.starts_with("refs/jj/keep")
                    && !rel.extension().is_some_and(|ext| ext == "lock"));
        }
        // Op-store first: `.jj/repo` usually sits inside the root, and only
        // `op_heads` distinguishes a finished operation from index/lock
        // noise (every op — ours or another client's — moves a head file).
        if path.starts_with(&self.repo_dir) {
            return self.is_op_head(path);
        }
        let Ok(rel) = path.strip_prefix(&self.root) else {
            return false;
        };
        if rel.as_os_str().is_empty() {
            return false;
        }
        if rel.starts_with(".jj") || rel.starts_with(".git") {
            // Working-copy state, locks: rewritten by every refresh,
            // including ours. Real changes always reach op_heads above.
            return false;
        }
        // A .gitignore edit changes what the chains below would say.
        if rel.file_name().is_some_and(|name| name == ".gitignore") {
            self.ignore_chains.clear();
            return true;
        }
        !self.is_ignored(rel, path)
    }

    /// Whether gitignores hide `rel`: global/repo base ignores plus every
    /// `.gitignore` from the root down to the path's directory. jj-lib
    /// matches exact paths only, so an ignored directory is found by
    /// walking the ancestors, each against the chain of its own parent —
    /// the same way the snapshot never descends into an ignored directory.
    fn is_ignored(&mut self, rel: &Path, abs: &Path) -> bool {
        let components: Vec<_> = rel.components().collect();
        let mut dir = PathBuf::new();
        for (i, component) in components.iter().enumerate() {
            let parent = dir.clone();
            dir.push(component);
            let Some(path_str) = slash_path(&dir) else {
                return false; // non-UTF-8 path: refresh rather than guess
            };
            let Ok(repo_path) = RepoPath::from_internal_string(&path_str) else {
                return false;
            };
            let chain = self.chain_for_dir(&parent);
            // A directory event must match directory patterns like
            // `target/`. The path may already be gone; treat unknown as a
            // file.
            let is_dir = i + 1 < components.len() || abs.is_dir();
            let ignored = if is_dir {
                chain.matches_dir(repo_path)
            } else {
                chain.matches_file(repo_path)
            };
            if ignored {
                return true;
            }
        }
        false
    }

    fn chain_for_dir(&mut self, rel_dir: &Path) -> Arc<GitIgnoreFile> {
        if let Some(chain) = self.ignore_chains.get(rel_dir) {
            return chain.clone();
        }
        let parent_chain = match rel_dir.parent() {
            Some(parent) => self.chain_for_dir(parent),
            None => self.base_ignores.clone(),
        };
        // Prefix is the directory the file applies to: the root, or
        // "sub/dir" below it — the same form the snapshot walk uses.
        let chain = slash_path(rel_dir)
            .and_then(|dir| RepoPathBuf::from_internal_string(dir).ok())
            .and_then(|prefix| {
                parent_chain
                    .chain_with_file(&prefix, self.root.join(rel_dir).join(".gitignore"))
                    .map_err(|err| tracing::warn!("unreadable .gitignore skipped: {err}"))
                    .ok()
            })
            .unwrap_or_else(|| parent_chain.clone());
        self.ignore_chains.insert(rel_dir.to_owned(), chain.clone());
        chain
    }
}

/// Slash-separated form of a relative path ("" for the root itself), the
/// shape gitignore matching expects. `None` for non-UTF-8 paths.
fn slash_path(rel: &Path) -> Option<String> {
    let parts: Option<Vec<&str>> = rel
        .components()
        .map(|c| c.as_os_str().to_str())
        .collect();
    Some(parts?.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_filter(root: &Path) -> EventFilter {
        EventFilter::new(
            root.to_owned(),
            root.join(".jj/repo"),
            GitIgnoreFile::empty(),
        )
    }

    #[test]
    fn classifies_op_store_and_state_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut filter = test_filter(&root);

        assert!(filter.is_relevant(&root.join(".jj/repo/op_heads/heads/abc123")));
        assert!(!filter.is_relevant(&root.join(".jj/repo/index/segments/x")));
        assert!(!filter.is_relevant(&root.join(".jj/working_copy/tree_state")));
        assert!(!filter.is_relevant(&root.join(".jj/working_copy/lock")));
        assert!(!filter.is_relevant(&root));
    }

    #[test]
    fn classifies_git_ref_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let mut filter = test_filter(&root);

        assert!(filter.is_relevant(&root.join(".git/HEAD")));
        assert!(filter.is_relevant(&root.join(".git/config")));
        assert!(!filter.is_relevant(&root.join(".git/config.lock")));
        assert!(filter.is_relevant(&root.join(".git/refs/heads/main")));
        assert!(filter.is_relevant(&root.join(".git/packed-refs")));
        assert!(!filter.is_relevant(&root.join(".git/HEAD.lock")));
        assert!(!filter.is_relevant(&root.join(".git/refs/heads/main.lock")));
        assert!(!filter.is_relevant(&root.join(".git/refs/jj/keep/abc")));
        assert!(!filter.is_relevant(&root.join(".git/index")));
        assert!(!filter.is_relevant(&root.join(".git/objects/ab/cdef")));

        let common = root.with_file_name("primary").join(".git");
        filter.git_common = common.clone();
        // A non-colocated workspace shares refs, but not the primary HEAD.
        assert!(!filter.is_relevant(&common.join("HEAD")));
        assert!(!filter.is_relevant(&common.join("config.worktree")));
        filter.git_private = common.join("worktrees/agent");
        assert!(filter.is_relevant(&common.join("worktrees/agent/config.worktree")));
        assert!(!filter.is_relevant(&common.join("worktrees/other/config.worktree")));
        assert!(filter.is_relevant(&common.join("refs/heads/main")));
        assert!(filter.is_relevant(&common.join("packed-refs")));
        assert!(filter.is_relevant(&common.join("worktrees/agent/HEAD")));
        assert!(!filter.is_relevant(&common.join("worktrees/other/HEAD")));
        assert!(!filter.is_relevant(&common.join("HEAD")));
    }

    #[test]
    fn working_copy_paths_respect_gitignore_chain() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join(".gitignore"), "/target\n*.log\n").unwrap();
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("sub/.gitignore"), "generated/\n").unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::create_dir_all(root.join("sub/generated")).unwrap();
        let mut filter = test_filter(&root);

        assert!(filter.is_relevant(&root.join("src/main.rs")));
        assert!(filter.is_relevant(&root.join("sub/lib.rs")));
        assert!(!filter.is_relevant(&root.join("target/debug/build.o")));
        assert!(!filter.is_relevant(&root.join("debug.log")));
        assert!(!filter.is_relevant(&root.join("sub/generated/out.ts")));

        // Editing a .gitignore is itself a change and resets the cache.
        assert!(filter.is_relevant(&root.join("sub/.gitignore")));
        assert!(filter.ignore_chains.is_empty());
    }

    #[test]
    fn external_repo_dir_uses_op_heads_rule() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let repo_dir = root.join("elsewhere/repo");
        let mut filter = EventFilter::new(
            root.join("workspace"),
            repo_dir.clone(),
            GitIgnoreFile::empty(),
        );

        assert!(filter.is_relevant(&repo_dir.join("op_heads/heads/abc")));
        assert!(!filter.is_relevant(&repo_dir.join("index/x")));
        assert!(!filter.is_relevant(&root.join("unrelated/file.rs")));
    }

    #[test]
    fn a_rescan_reloads_ignores_even_without_event_paths() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();
        let mut filter = test_filter(root);
        assert!(!filter.is_relevant(&root.join("build.log")));
        std::fs::write(root.join(".gitignore"), "").unwrap();

        let rescan =
            notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
        assert_eq!(classify(&rescan, &mut filter), Dirty::Files);
        assert!(filter.is_relevant(&root.join("build.log")));
    }

    #[test]
    fn a_rename_onto_gitignore_invalidates_cached_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut filter = test_filter(root);
        assert!(filter.is_relevant(&root.join("build.log")));
        std::fs::write(root.join(".gitignore"), "*.log\n").unwrap();

        let rename = notify::Event::new(notify::EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::Both,
        )))
        .add_path(root.join("ignore.tmp"))
        .add_path(root.join(".gitignore"));
        assert_eq!(classify(&rename, &mut filter), Dirty::Files);
        assert!(!filter.is_relevant(&root.join("build.log")));
    }

    #[test]
    fn queued_events_cannot_delay_a_due_refresh() {
        let dir = tempfile::tempdir().unwrap();
        let mut filter = test_filter(dir.path());
        let (events, rx) = mpsc::channel();
        for name in [".jj/repo/op_heads/heads/abc", "b"] {
            let event = notify::Event::new(notify::EventKind::Any).add_path(dir.path().join(name));
            events.send(Ok(event)).unwrap();
        }
        drop(events);

        let (fired, calls) = mpsc::channel();
        debounce_loop(
            &rx,
            &mut filter,
            &move |ops_only| fired.send(ops_only).unwrap(),
            Duration::ZERO,
        );
        assert_eq!(calls.try_iter().collect::<Vec<_>>(), [true, false]);
    }

    #[test]
    fn watcher_fires_on_file_edits_and_settles() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".jj/repo/op_heads/heads")).unwrap();
        std::fs::write(root.join(".gitignore"), "/ignored\n").unwrap();
        std::fs::create_dir_all(root.join("ignored")).unwrap();

        let git = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let private = external.path();
        std::fs::create_dir_all(git.path().join("refs/heads")).unwrap();
        let (tx, rx) = mpsc::channel();
        let _watcher = RepoWatcher::start(
            root,
            &root.join(".jj/repo"),
            Some((Some(private), git.path())),
            GitIgnoreFile::empty(),
            Box::new(move |ops_only| {
                tx.send(ops_only).ok();
            }),
        )
        .unwrap();
        // FSEvents needs a beat to arm before it reports changes.
        std::thread::sleep(Duration::from_millis(300));

        let head = root.join(".jj/repo/op_heads/heads/abc");
        std::fs::write(&head, "").unwrap();
        // FSEvents can attach a rescan or a late setup event to the first
        // burst. The exact classification is tested with queued events above.
        rx.recv_timeout(Duration::from_secs(10)).expect("head event");
        std::fs::write(root.join("notes.txt"), "hello").unwrap();
        std::fs::remove_file(head).unwrap();
        assert!(!rx.recv_timeout(Duration::from_secs(10)).unwrap());

        // The quiet period coalesces a burst into one callback.
        std::fs::write(root.join("a.txt"), "a").unwrap();
        std::fs::write(root.join("b.txt"), "b").unwrap();
        rx.recv_timeout(Duration::from_secs(10))
            .expect("watcher fires for the burst");
        assert!(
            rx.recv_timeout(Duration::from_millis(700)).is_err(),
            "burst coalesces into one callback"
        );
        for path in [
            private.join("HEAD"),
            private.join("config.worktree"),
            git.path().join("refs/heads/main"),
            git.path().join("config"),
        ] {
            std::fs::write(path, "moved").unwrap();
            assert!(!rx.recv_timeout(Duration::from_secs(5)).expect("linked ref change"));
        }
    }
}
