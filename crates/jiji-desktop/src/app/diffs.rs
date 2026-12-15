//! Reading diffs: what names one, the small cache of the ones already
//! read and laid out, and the reads in flight, which everyone who asks for
//! the same diff shares.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use futures::future::{FutureExt as _, Shared};
use gpui::{BackgroundExecutor, Context, Priority, Task};
use jiji_core::snapshot::RepoSnapshot;

use super::AppModel;
use crate::diff::model::Prepared;
use crate::diff::page::Page;
use crate::host::{CommandError, Host, HostResult};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadKind {
    Selected,
    Neighbor,
    Restore,
}

/// Which diff: a repo at one operation, a change, and what it is measured
/// from (`None` is its parent).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct DiffKey {
    pub repo: String,
    pub op: String,
    pub from: Option<String>,
    pub id: String,
    pub ignore_whitespace: bool,
}

impl DiffKey {
    /// Match the exact subject selected on the first open. A hidden
    /// or divergent working copy opens to the overview instead.
    pub(super) fn working_copy(snapshot: &RepoSnapshot) -> Option<Self> {
        Self::parent(snapshot, &snapshot.working_copy)
    }

    fn parent(snapshot: &RepoSnapshot, id: &str) -> Option<Self> {
        super::find_node(snapshot, id)?;
        let head = snapshot
            .operations
            .iter()
            .find(|op| op.is_current)
            .or_else(|| snapshot.operations.first())?;
        Some(Self {
            repo: snapshot.repo_path.clone(),
            op: head.id.clone(),
            id: id.to_owned(),
            from: None,
            ignore_whitespace: false,
        })
    }

    pub(super) fn read(
        &self,
        host: Arc<Host>,
        executor: &BackgroundExecutor,
        kind: ReadKind,
    ) -> PendingDiff {
        crate::headless::timing("read", &self.id, 0);
        let read = self.clone();
        let priority = match kind {
            ReadKind::Selected => Priority::High,
            ReadKind::Neighbor => Priority::Medium,
            ReadKind::Restore => Priority::Low,
        };
        let highlight = (kind != ReadKind::Neighbor).then(|| executor.clone());
        executor
            .spawn_with_priority(priority, async move {
                crate::headless::timing("worker", &read.id, 0);
                let path = Path::new(&read.repo);
                if let Some(reader) = host.backend_for(path).paged_diff(
                    path,
                    &read.op,
                    read.from.as_deref(),
                    &read.id,
                    read.ignore_whitespace,
                )? {
                    crate::headless::timing("index", &read.id, reader.file_count());
                    // A provisional path can disappear during pairing.
                    // Let the matcher run before compiling its grammar.
                    if !reader.renames_pending() {
                        if let (Some(executor), Some(path)) = (&highlight, reader.path(0)) {
                            crate::diff::highlight::warm(path, executor);
                        }
                    }
                    let first = Page::first(reader)?;
                    // The window may still be handling input. Start styling
                    // the requested preview in parallel. Speculative neighbor
                    // reads at normal priority still stop at layout.
                    if let Some(executor) = &highlight {
                        first.highlighting(executor);
                    }
                    crate::headless::timing("prepared", &read.id, first.doc().lines.len());
                    return Ok(first);
                }
                let diff = host.backend_for(path).diff_at_operation(
                    path,
                    &read.op,
                    read.from.as_deref(),
                    &read.id,
                    read.ignore_whitespace,
                )?;
                Ok::<_, CommandError>(Prepared::new(Arc::new(diff)))
            })
            .shared()
    }

    pub fn editable(&self) -> bool {
        self.from.is_none() && !self.ignore_whitespace
    }

    /// The same comparison, whatever operation it was read at.
    pub fn same_comparison(&self, other: &DiffKey) -> bool {
        self.repo == other.repo
            && self.from == other.from
            && self.id == other.id
            && self.ignore_whitespace == other.ignore_whitespace
    }
}

/// A read under way, for whoever is waiting on it.
pub type PendingDiff = Shared<Task<HostResult<Prepared>>>;

/// What asking for a diff gets.
#[derive(Clone)]
pub enum DiffRead {
    /// Read and laid out already: it can go on screen now.
    Ready(Prepared),
    /// On its way, by this request or one before it.
    Pending(PendingDiff),
}

impl DiffRead {
    /// Work started before a click can be reused only for the original
    /// preview. A diff with the same key may have been replaced by a page.
    pub fn same_read(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Pending(a), Self::Pending(b)) => a.ptr_eq(b),
            (Self::Ready(a), Self::Ready(b)) => Arc::ptr_eq(a.doc(), b.doc()),
            (Self::Pending(task), Self::Ready(doc)) | (Self::Ready(doc), Self::Pending(task)) => {
                task.peek().is_some_and(|result| {
                    result
                        .as_ref()
                        .is_ok_and(|done| Arc::ptr_eq(done.doc(), doc.doc()))
                })
            }
        }
    }
}

/// Diffs are cached per repo operation, laid out: re-selecting a change
/// shows it without a read or a rebuild, and snapshot republishes that
/// record no new operation (view switches, converged refreshes) skip the
/// backend entirely.
#[derive(Default)]
pub struct DiffCache {
    entries: Vec<(DiffKey, Prepared)>,
    /// Reads under way, by what they read: a selection that arrives while
    /// its diff is being prefetched waits on that read.
    pub(crate) inflight: HashMap<DiffKey, PendingDiff>,
}

const MAX_CACHED_DIFFS: usize = 16;
const MAX_CACHED_BYTES: usize = 64 << 20;

impl DiffCache {
    pub fn get(&mut self, key: &DiffKey) -> Option<Prepared> {
        let at = self.entries.iter().position(|(cached, _)| cached == key)?;
        // Most recently used last.
        let entry = self.entries.remove(at);
        let prepared = entry.1.clone();
        self.entries.push(entry);
        Some(prepared)
    }

    fn contains(&self, key: &DiffKey) -> bool {
        self.entries.iter().any(|(cached, _)| cached == key)
    }

    fn bytes(&self) -> usize {
        self.entries.iter().map(|(_, p)| p.estimated_bytes()).sum()
    }

    /// Restore in order of distance from the active tab. Later restores
    /// must not evict the active page or an already prepared neighbor.
    pub(super) fn room_for_restore(&self, bytes: usize) -> bool {
        self.entries.len() < MAX_CACHED_DIFFS && self.bytes() + bytes <= MAX_CACHED_BYTES
    }

    fn insert_restored(&mut self, key: DiffKey, prepared: Prepared) -> bool {
        if !self.room_for_restore(prepared.estimated_bytes()) {
            return false;
        }
        self.entries.insert(0, (key, prepared));
        true
    }

    fn extend_restored(&mut self, key: &DiffKey, first: &Prepared, next: Prepared) {
        let room = MAX_CACHED_BYTES - self.bytes();
        let Some((_, cached)) = self.entries.iter_mut().find(|(k, _)| k == key) else {
            return;
        };
        // A foreground read may have already advanced or evicted this page.
        if Arc::ptr_eq(cached.doc(), first.doc())
            && next.estimated_bytes() <= room + cached.estimated_bytes()
        {
            *cached = next;
        }
    }

    pub(crate) fn insert(&mut self, key: DiffKey, prepared: Prepared) {
        self.insert_with_budget(key, prepared, MAX_CACHED_BYTES);
    }

    fn insert_with_budget(&mut self, key: DiffKey, prepared: Prepared, limit: usize) {
        let bytes = prepared.estimated_bytes();
        // A giant expanded diff must not flush all the user's warm entries.
        if bytes > limit {
            return;
        }
        self.entries.retain(|(cached, _)| *cached != key);
        let mut total = bytes + self.bytes();
        while self.entries.len() >= MAX_CACHED_DIFFS || total > limit {
            total -= self.entries.remove(0).1.estimated_bytes();
        }
        self.entries.push((key, prepared));
    }
}

impl AppModel {
    /// Start the local read on press. A watcher may have advanced the
    /// operation or the selection may have fallen out of the cache.
    /// Release still chooses the tab and looks up its then-current key.
    pub fn prepare_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.iter().find(|tab| tab.id == id) else {
            return;
        };
        if id == self.active_id || tab.ui.section != super::Section::Workbench {
            return;
        }
        let Some(snapshot) = &tab.snapshot else {
            return;
        };
        if jiji_core::remote::is_remote(&snapshot.repo_path) {
            return;
        }
        // Switching back clears a range and opens the selection against
        // its parent. Never open a dormant repo or refresh it on press.
        let key = if tab.seen {
            tab.ui
                .selected_node
                .as_deref()
                .and_then(|node| DiffKey::parent(snapshot, node))
        } else {
            DiffKey::working_copy(snapshot)
        };
        let Some(key) = key else { return };
        if let DiffRead::Ready(prepared) = self.fetch_diff(key, cx) {
            prepared.highlighting(cx.background_executor());
        }
    }

    /// One diff, from the cache when it has it, else from the read in
    /// flight for it or a new one.
    pub fn fetch_diff(&mut self, key: DiffKey, cx: &mut Context<Self>) -> DiffRead {
        match self.diffs.get(&key) {
            Some(prepared) => DiffRead::Ready(prepared),
            None => {
                // A prefetch can finish while the window is opening.
                // Poll once without waiting so the first frame includes
                // the diff even before the cache task runs.
                if let Some(pending) = self.diffs.inflight.get(&key) {
                    if let Some(Ok(prepared)) = pending.clone().now_or_never() {
                        return DiffRead::Ready(prepared);
                    }
                }
                DiffRead::Pending(self.read_diff(key, ReadKind::Selected, cx))
            }
        }
    }

    /// Warm the cache for a diff the reader is one step away from.
    pub fn prefetch_diff(&mut self, key: DiffKey, cx: &mut Context<Self>) {
        if !self.diffs.contains(&key) {
            // Nobody waits on it: the read lands in the cache by itself.
            drop(self.read_diff(key, ReadKind::Neighbor, cx));
        }
    }

    /// The backend read and the layout, both off the UI thread, started
    /// once however many ask; the result lands in the cache.
    fn read_diff(&mut self, key: DiffKey, kind: ReadKind, cx: &mut Context<Self>) -> PendingDiff {
        if let Some(pending) = self.diffs.inflight.get(&key) {
            return pending.clone();
        }
        let pending = key.read(self.host.clone(), cx.background_executor(), kind);
        self.track_diff(key, pending.clone(), kind, cx).detach();
        pending
    }

    /// An early read can race a recorded preview. Keep whichever got
    /// to the cache first.
    pub(super) fn track_diff(
        &mut self,
        key: DiffKey,
        pending: PendingDiff,
        kind: ReadKind,
        cx: &mut Context<Self>,
    ) -> Task<()> {
        if self.diffs.contains(&key) || self.diffs.inflight.contains_key(&key) {
            return Task::ready(());
        }
        self.diffs.inflight.insert(key.clone(), pending.clone());
        cx.spawn(async move |this, cx| {
            let read = pending.await;
            let Ok(Some(first)) = this.update(cx, |this, _| {
                this.diffs.inflight.remove(&key);
                let prepared = read.ok()?;
                // A fast follow-up page may already have replaced the preview.
                if this.diffs.contains(&key) {
                    return None;
                }
                if kind != ReadKind::Restore || this.tab().path.as_ref() == Some(&key.repo) {
                    this.diffs.insert(key.clone(), prepared);
                    return None;
                }
                this.diffs
                    .insert_restored(key.clone(), prepared.clone())
                    .then_some(prepared)
            }) else {
                return;
            };

            // Make the first hunk available immediately. If it is short,
            // warm the visible files below it without holding up a switch.
            let preview = first.clone();
            let Some(next) = cx
                .background_executor()
                .spawn_with_priority(
                    Priority::Low,
                    async move { Page::restore_viewport(&preview) },
                )
                .await
            else {
                return;
            };
            next.highlighting(cx.background_executor());
            let _ = this.update(cx, |this, _| {
                this.diffs.extend_restored(&key, &first, next);
            });
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use gpui::TestAppContext;

    use super::{DiffKey, DiffRead};

    #[gpui::test]
    fn a_working_copy_rewritten_during_a_diff_read_keeps_the_new_file_on_screen(
        cx: &mut TestAppContext,
    ) {
        use crate::{diff::page::Page, shell::Shell, views::workbench::WorkbenchView};
        use futures::{channel::oneshot, FutureExt as _};
        use jiji_core::RepoBackend as _;

        let dir = crate::testing::scratch("diff-rewrite");
        let repo = crate::testing::jj_repo(&dir, "repo");
        let path = Path::new(&repo);
        std::fs::write(path.join("before.txt"), "first\n").unwrap();
        let writer = jiji_core::JjBackend::default();
        let snapshot = writer.refresh(path).unwrap();
        let old = DiffKey::working_copy(&snapshot).unwrap();

        // Pause after the operation and trees are pinned but before the
        // first page has been read. No wall-clock waits or production hooks.
        let model = crate::testing::install(&dir, cx);
        let host = model.read_with(cx, |m, _| m.host.clone());
        let reader = host
            .backend_for(path)
            .paged_diff(path, &old.op, None, &old.id, false)
            .unwrap()
            .unwrap();
        let (release, wait) = oneshot::channel();
        let pending = cx
            .executor()
            .spawn(async move {
                wait.await.unwrap();
                Page::first(reader).map_err(crate::host::CommandError::from)
            })
            .shared();
        model.update(cx, |m, cx| {
            m.plant_repo(snapshot, cx);
            m.track_diff(old.clone(), pending.clone(), super::ReadKind::Selected, cx)
                .detach();
        });
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        let path_on_screen = |cx: &mut TestAppContext| {
            view.read_with(cx, |view, cx| view.visible_path(&repo, &old.id, cx))
        };
        assert!(path_on_screen(cx).is_none());
        // A second jj session replaces the file under the same change ID.
        std::fs::rename(path.join("before.txt"), path.join("after.txt")).unwrap();
        let next = writer.refresh(path).unwrap();
        let new = DiffKey::working_copy(&next).unwrap();
        assert_eq!(old.id, new.id);
        assert_ne!(old.op, new.op);
        model.update(cx, |m, cx| m.apply_snapshot(Arc::new(next), cx));
        cx.run_until_parked();
        assert_eq!(path_on_screen(cx).as_deref(), Some("after.txt"));
        release.send(()).unwrap();
        cx.run_until_parked();
        assert_eq!(path_on_screen(cx).as_deref(), Some("after.txt"));
        model.update(cx, |m, _| {
            assert_eq!(
                m.diffs.get(&old).unwrap().diff().files[0].path,
                "before.txt"
            );
            assert_eq!(m.diffs.get(&new).unwrap().diff().files[0].path, "after.txt");
            assert!(m.diffs.inflight.is_empty());
        });
    }

    #[gpui::test]
    fn a_launch_read_is_ready_before_its_cache_task_runs(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("diff-launch");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let mut snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        let key = DiffKey::working_copy(&snapshot).unwrap();
        assert_eq!(key.id, snapshot.working_copy);
        snapshot.operations.reverse();
        assert_eq!(DiffKey::working_copy(&snapshot).unwrap(), key);
        let host = model.read_with(cx, |model, _| model.host.clone());
        let pending = key.read(host, &cx.executor(), super::ReadKind::Selected);
        cx.run_until_parked();

        model.update(cx, |model, cx| {
            model
                .track_diff(key.clone(), pending.clone(), super::ReadKind::Selected, cx)
                .detach();
            let DiffRead::Ready(opened) = model.fetch_diff(key.clone(), cx) else {
                panic!("a completed worker should not cost another frame");
            };
            assert!(same(&opened, pending.peek().unwrap().as_ref().unwrap()));
            assert!(model.diffs.get(&key).is_none());
        });
        cx.run_until_parked();
        model.update(cx, |model, _| {
            assert!(model.diffs.inflight.is_empty());
            assert!(model.diffs.get(&key).is_some());
            let mut next = key.clone();
            next.op = "rewritten".into();
            assert!(model.diffs.get(&next).is_none());
        });
        snapshot.nodes.retain(|node| node.id != key.id);
        assert!(DiffKey::working_copy(&snapshot).is_none());
    }

    #[gpui::test]
    fn a_prefetch_and_a_selection_of_one_diff_share_its_read(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("diff-read-shared");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(&repo));
        let key = DiffKey {
            repo: repo.clone(),
            ignore_whitespace: false,
            op: snapshot.operations[0].id.clone(),
            from: None,
            id: "mvkortsq".into(),
        };
        // The graph's neighbour, warmed; then selected before it lands.
        model.update(cx, |model, cx| model.prefetch_diff(key.clone(), cx));
        let prefetching = model.read_with(cx, |model, _| model.diffs.inflight[&key].clone());
        let selected = model.update(cx, |model, cx| model.fetch_diff(key.clone(), cx));
        let preview = DiffRead::Pending(prefetching.clone());
        let replacement = DiffRead::Ready(prepared(&key.id));
        assert!(preview.same_read(&selected));
        assert!(!preview.same_read(&replacement));
        let DiffRead::Pending(selected) = selected else {
            panic!("nothing has landed yet");
        };
        assert!(
            selected.ptr_eq(&prefetching),
            "a second read of the same diff"
        );
        cx.run_until_parked();
        let shown = selected
            .peek()
            .cloned()
            .expect("the read is done")
            .expect("the mock reads it");

        // Shown once, it is highlighted once.
        let executor = cx.executor();
        let highlighting = shown.highlighting(&executor).as_ptr();
        cx.run_until_parked();

        // Back to it later: the same laid-out document, at once, with the
        // colours its first showing gave it.
        let again = model.update(cx, |model, cx| model.fetch_diff(key.clone(), cx));
        assert!(preview.same_read(&again));
        assert!(again.same_read(&DiffRead::Ready(shown.clone())));
        assert!(!again.same_read(&replacement));
        assert!(!preview.same_read(&replacement));
        let DiffRead::Ready(again) = again else {
            panic!("the cache has it");
        };
        assert!(Arc::ptr_eq(again.doc(), shown.doc()));
        let doc = again.doc();
        assert!((0..doc.lines.len() as u32).any(|line| !doc.marks(line).is_empty()));
        assert_eq!(again.highlighting(&executor).as_ptr(), highlighting);
        model.read_with(cx, |model, _| assert!(model.diffs.inflight.is_empty()));
    }

    // ── Ported from the Tauri app's diffcache.test.ts ──

    use super::{DiffCache, MAX_CACHED_DIFFS};
    use crate::diff::model::Prepared;

    fn key(repo: &str, op: &str, from: Option<&str>, id: &str) -> DiffKey {
        DiffKey {
            repo: repo.into(),
            ignore_whitespace: false,
            op: op.into(),
            from: from.map(str::to_owned),
            id: id.into(),
        }
    }

    fn prepared(id: &str) -> Prepared {
        Prepared::new(Arc::new(jiji_core::snapshot::ChangeDiff {
            id: id.into(),
            from: None,
            files: vec![],
            truncated: false,
        }))
    }

    fn same(a: &Prepared, b: &Prepared) -> bool {
        Arc::ptr_eq(a.doc(), b.doc())
    }

    #[test]
    fn the_cache_keys_on_repo_operation_base_and_change() {
        let mut cache = DiffCache::default();
        // Nothing until something is read.
        assert!(cache.get(&key("/repo", "op", None, "zzz")).is_none());
        let (one, two) = (prepared("same"), prepared("same"));
        cache.insert(key("/repo one", "op", None, "same"), one.clone());
        cache.insert(key("/repo two", "op", None, "same"), two.clone());
        assert!(same(
            &cache.get(&key("/repo one", "op", None, "same")).unwrap(),
            &one
        ));
        assert!(same(
            &cache.get(&key("/repo two", "op", None, "same")).unwrap(),
            &two
        ));
        // A comparison is its own entry, and a new operation reads anew.
        let compared = prepared("same");
        cache.insert(
            key("/repo one", "op", Some("base"), "same"),
            compared.clone(),
        );
        assert!(same(
            &cache
                .get(&key("/repo one", "op", Some("base"), "same"))
                .unwrap(),
            &compared
        ));
        assert!(same(
            &cache.get(&key("/repo one", "op", None, "same")).unwrap(),
            &one
        ));
        assert!(cache
            .get(&key("/repo one", "op-next", None, "same"))
            .is_none());
    }

    #[test]
    fn restoring_a_tab_cannot_evict_a_visited_diff_or_replace_a_newer_page() {
        let mut cache = DiffCache::default();
        let at = |id: &str| key("/repo", "op", None, id);
        let first = prepared("first");
        let current = prepared("current");
        cache.insert(at("a"), current.clone());
        assert!(cache.insert_restored(at("b"), first.clone()));
        cache.insert(at("b"), current.clone());
        cache.extend_restored(&at("b"), &first, prepared("late"));
        assert!(same(&cache.get(&at("b")).unwrap(), &current));
        for i in 2..MAX_CACHED_DIFFS {
            assert!(cache.insert_restored(at(&i.to_string()), prepared("other")));
        }
        assert!(!cache.insert_restored(at("extra"), prepared("extra")));
        cache.insert(at("visited"), prepared("visited"));
        assert!(same(&cache.get(&at("a")).unwrap(), &current));
    }

    #[test]
    fn past_its_cap_the_cache_lets_go_of_what_was_used_longest_ago() {
        let mut cache = DiffCache::default();
        let at = |id: &str| key("/repo", "op", None, id);
        cache.insert(at("keep"), prepared("keep"));
        for fill in 0..MAX_CACHED_DIFFS - 1 {
            cache.insert(at(&format!("fill{fill}")), prepared("fill"));
        }
        // Shown again: the oldest read is the one in use now.
        assert!(cache.get(&at("keep")).is_some());
        cache.insert(at("one-more"), prepared("one-more"));
        assert!(cache.get(&at("keep")).is_some());
        assert!(cache.get(&at("fill0")).is_none());
    }

    #[test]
    fn byte_cap_accounts_for_replacement_and_bypasses_giant_reads() {
        let mut cache = DiffCache::default();
        let at = |id: &str| key("/repo", "op", None, id);
        let doc = prepared("a");
        let limit = doc.estimated_bytes() * 2;
        for id in ["a", "b", "a", "c"] {
            cache.insert_with_budget(at(id), doc.clone(), limit);
        }
        cache.insert_with_budget(at("giant"), prepared(&"a".repeat(limit)), limit);
        assert!(cache.get(&at("a")).is_some());
        assert!(cache.get(&at("b")).is_none());
        assert!(cache.get(&at("c")).is_some());
        assert!(cache.get(&at("giant")).is_none());
    }

    fn mock_key(repo: &str, from: Option<&str>, id: &str) -> DiffKey {
        let snapshot = jiji_core::mock::mock_snapshot(Path::new(repo));
        key(repo, &snapshot.operations[0].id, from, id)
    }

    #[gpui::test]
    fn a_tab_press_prepares_its_selection_without_activating_it(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton::Left, VisualTestContext};

        let dir = crate::testing::scratch("diff-tab-press");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let key = mock_key(&repo, None, "mvkortsq");
        let window = cx.add_window(crate::shell::Shell::new);
        model.update(cx, |m, cx| m.open_repo_at(repo.clone(), cx));
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            m.select_node(Some(key.id.clone()), cx);
            m.new_tab(cx);
        });
        cx.run_until_parked();
        // The comparison could have fallen out of the LRU or the
        // background watcher could have published a new operation.
        model.update(cx, |m, _| m.diffs = DiffCache::default());
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        let tab = cx.debug_bounds("repo-tab-1").unwrap().center();
        let none = Modifiers::none();
        cx.simulate_mouse_move(tab, None, none);
        cx.simulate_mouse_down(tab, Left, none);
        cx.run_until_parked();
        let preview = model.update(&mut cx, |m, _| {
            assert!(m.repo_path().is_none());
            m.diffs.get(&key).expect("the selected change is ready")
        });
        let outside = tab + gpui::point(gpui::px(0.), gpui::px(60.));
        cx.simulate_mouse_move(outside, Some(Left), none);
        cx.simulate_mouse_up(outside, Left, none);
        cx.run_until_parked();
        assert!(model.read_with(&cx, |m, _| m.repo_path().is_none()));
        cx.simulate_mouse_move(tab, None, none);
        cx.simulate_mouse_down(tab, Left, none);
        cx.simulate_mouse_up(tab, Left, none);
        cx.run_until_parked();
        model.update(&mut cx, |m, _| {
            assert_eq!(m.repo_path(), Some(repo));
            assert_eq!(m.ui().selected_node.as_ref(), Some(&key.id));
            assert!(same(&preview, &m.diffs.get(&key).unwrap()));
        });
    }

    #[gpui::test]
    fn a_press_can_warm_a_local_row_but_only_release_changes_selection(cx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton::Left, VisualTestContext};

        let dir = crate::testing::scratch("diff-press");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let key = mock_key(&repo, None, "mvkortsq");
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        let window = cx.add_window(crate::shell::Shell::new);
        cx.run_until_parked();
        let mut visual = VisualTestContext::from_window(window.into(), cx);
        let cx = &mut visual;
        let row = cx
            .debug_bounds("graph-row-mvkortsq")
            .expect("grandparent")
            .center();
        let selected = |cx: &VisualTestContext| {
            model.read_with(cx, |m, _| m.ui().selected_node.clone().unwrap())
        };
        assert_eq!(selected(cx), "ktpqsmxw");
        let cached = |cx: &mut VisualTestContext| model.update(cx, |m, _| m.diffs.get(&key));
        assert!(cached(cx).is_none(), "outside the usual neighbor prefetch");
        let none = Modifiers::none();
        cx.simulate_mouse_move(row, None, none);
        cx.simulate_mouse_down(row, Left, none);
        cx.run_until_parked();
        let preview = cached(cx).expect("the press prepared a preview");
        assert_eq!(selected(cx), "ktpqsmxw");
        cx.simulate_mouse_up(row, Left, none);
        cx.run_until_parked();
        assert_eq!(selected(cx), "mvkortsq");
        assert!(same(&preview, &cached(cx).unwrap()));
    }

    #[gpui::test]
    fn reads_of_one_change_in_two_repos_are_two_reads(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("diff-read-two-repos");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let other = dir.join("other");
        std::fs::create_dir_all(other.join(".jj")).unwrap();
        let other = other.to_string_lossy().into_owned();
        let (first, second) = (
            mock_key(&repo, None, "mvkortsq"),
            mock_key(&other, None, "mvkortsq"),
        );
        let reads = model.update(cx, |model, cx| {
            (
                model.fetch_diff(first.clone(), cx),
                model.fetch_diff(second.clone(), cx),
            )
        });
        let (DiffRead::Pending(a), DiffRead::Pending(b)) = reads else {
            panic!("nothing is cached yet");
        };
        assert!(!a.ptr_eq(&b));
        cx.run_until_parked();
        model.update(cx, |model, _| {
            let (a, b) = (
                model.diffs.get(&first).unwrap(),
                model.diffs.get(&second).unwrap(),
            );
            assert!(!same(&a, &b));
        });
    }

    #[gpui::test]
    fn a_comparison_is_read_from_its_base_and_cached_apart(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("diff-read-compare");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let (parent, compared) = (
            mock_key(&repo, None, "lwnouzpy"),
            mock_key(&repo, Some("uvkmrtpz"), "lwnouzpy"),
        );
        model.update(cx, |model, cx| {
            model.prefetch_diff(parent.clone(), cx);
            model.prefetch_diff(compared.clone(), cx);
        });
        cx.run_until_parked();
        model.update(cx, |model, _| {
            let parent = model.diffs.get(&parent).expect("the parent diff landed");
            let compared = model.diffs.get(&compared).expect("the comparison landed");
            assert_eq!(parent.diff().from, None);
            assert_eq!(compared.diff().from.as_deref(), Some("uvkmrtpz"));
        });
    }

    #[gpui::test]
    fn a_failed_read_is_not_kept_and_a_prefetch_shrugs_one_off(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("diff-read-failure");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let at = mock_key(&repo, None, "mvkortsq");
        let (jj, away) = (Path::new(&repo).join(".jj"), dir.join("jj-away"));
        std::fs::rename(&jj, &away).unwrap();
        let read = model.update(cx, |model, cx| model.fetch_diff(at.clone(), cx));
        let DiffRead::Pending(read) = read else {
            panic!("nothing is cached yet");
        };
        // A warm-up of something else that fails is nobody's error.
        let warm = mock_key(&repo, None, "lwnouzpy");
        model.update(cx, |model, cx| model.prefetch_diff(warm.clone(), cx));
        cx.run_until_parked();
        assert!(read.peek().unwrap().is_err());
        model.update(cx, |model, _| {
            assert!(model.diffs.get(&at).is_none() && model.diffs.get(&warm).is_none());
            assert!(model.diffs.inflight.is_empty());
        });
        // The repository is back: asking again reads again, and it lands.
        std::fs::rename(&away, &jj).unwrap();
        let again = model.update(cx, |model, cx| model.fetch_diff(at.clone(), cx));
        assert!(matches!(again, DiffRead::Pending(_)));
        cx.run_until_parked();
        model.update(cx, |model, _| assert!(model.diffs.get(&at).is_some()));
    }

    #[gpui::test]
    fn a_prefetch_warms_the_cache_once(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("diff-prefetch");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let at = mock_key(&repo, None, "mvkortsq");
        model.update(cx, |model, cx| model.prefetch_diff(at.clone(), cx));
        cx.run_until_parked();
        let read = model.update(cx, |model, cx| model.fetch_diff(at.clone(), cx));
        assert!(matches!(read, DiffRead::Ready(_)));
        // Warming what is there already starts no read.
        model.update(cx, |model, cx| {
            model.prefetch_diff(at.clone(), cx);
            assert!(model.diffs.inflight.is_empty());
        });
    }
}
