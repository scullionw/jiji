//! The tab strip: what each tab is called, switching and closing, and
//! opening a repository into the right one.

use std::path::PathBuf;
use std::sync::Arc;

use gpui::{AppContext as _, Context, Priority, PromptLevel, Task};
use jiji_core::remote::is_remote;
use jiji_core::snapshot::{RepoSnapshot, SnapshotView};

use super::{diffs::ReadKind, AppEvent, AppModel, ClosedTab, Section, MAX_CLOSED};
use crate::host::HostResult;

/// The tab strip's label: the repo's name, its path's last segment while
/// the name has not arrived, or the empty-tab placeholder.
pub fn tab_label(name: Option<&str>, path: Option<&str>) -> String {
    if let Some(name) = name.filter(|name| !name.is_empty()) {
        return name.to_owned();
    }
    path.and_then(|path| path.trim_end_matches('/').rsplit('/').next())
        .filter(|base| !base.is_empty())
        .unwrap_or("New Tab")
        .to_owned()
}

#[derive(Debug, Clone, PartialEq)]
pub struct TabTitle {
    pub label: String,
    /// The enclosing directories that tell this tab apart from others
    /// sharing its label; `None` while the label is unique.
    pub hint: Option<String>,
}

/// Labels for a strip of tabs, disambiguated the way editors do for
/// same-named files: repos sharing a name each gain the shortest run of
/// parent directories that no other shares.
pub fn tab_titles(tabs: &[(u64, Option<&str>, Option<&str>)]) -> Vec<(u64, TabTitle)> {
    let mut titles: Vec<(u64, TabTitle)> = tabs
        .iter()
        .map(|&(id, name, path)| {
            (
                id,
                TabTitle {
                    label: tab_label(name, path),
                    hint: None,
                },
            )
        })
        .collect();
    let parents: Vec<Option<Vec<&str>>> = tabs
        .iter()
        .map(|&(_, _, path)| {
            path.map(|path| {
                let mut segments: Vec<&str> = path.trim_end_matches('/').split('/').collect();
                segments.pop();
                segments
            })
        })
        .collect();
    let tail = |segments: &[&str], depth: usize| {
        segments[segments.len().saturating_sub(depth)..].join("/")
    };
    for ix in 0..tabs.len() {
        let Some(mine) = &parents[ix] else { continue };
        let group: Vec<usize> = (0..tabs.len())
            .filter(|&other| {
                other != ix
                    && parents[other].is_some()
                    && titles[other].1.label == titles[ix].1.label
            })
            .collect();
        if group.is_empty() {
            continue;
        }
        let mut depth = 1;
        while depth < mine.len()
            && group
                .iter()
                .any(|&other| tail(parents[other].as_ref().unwrap(), depth) == tail(mine, depth))
        {
            depth += 1;
        }
        let hint = tail(mine, depth);
        titles[ix].1.hint = Some(if hint.is_empty() { "/".into() } else { hint });
    }
    titles
}

impl AppModel {
    /// Give the visible repo a head start. Then restore its neighbors
    /// one at a time, so the first switch can use a live graph and diff
    /// without making a launch scan every working copy at once.
    pub(super) fn restore_tabs(&mut self, active: usize, cx: &mut Context<Self>) {
        let Some(path) = self.tabs[active].path.clone() else {
            return;
        };
        let first = self.open_repo_into(self.active_id, path, cx);
        let count = self.tabs.len();
        if count == 1 {
            first.detach();
            return;
        }
        let mut queue: Vec<_> = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != active)
            .map(|(i, tab)| {
                let distance = i.abs_diff(active);
                (distance.min(count - distance), tab.id)
            })
            .collect();
        queue.sort_unstable();
        cx.spawn(async move |this, cx| {
            first.await;
            for (_, id) in queue {
                let Ok(next) = this.update(cx, |m, cx| m.restore_tab(id, cx)) else {
                    break;
                };
                if let Some(next) = next {
                    next.await;
                }
            }
        })
        .detach();
    }

    fn restore_tab(&mut self, id: u64, cx: &mut Context<Self>) -> Option<Task<()>> {
        self.window?;
        let tab = self.tab_by_id(id)?;
        if tab.snapshot.is_some() || tab.opening.is_some() || tab.ui.error.is_some() {
            return None;
        }
        let path = tab.path.clone()?;
        Some(self.open_repo_into(id, path, cx))
    }

    pub(super) fn switch_to_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.active_id == id || !self.tabs.iter().any(|tab| tab.id == id) {
            return;
        }
        self.active_id = id;
        self.intent = None;
        self.menu = None;
        self.overlay = None;
        let tab = self.tab_mut();
        tab.ui.selected_range = None;
        if tab.snapshot.is_some() && !tab.seen {
            Self::select_working_copy(tab);
        }
        self.persist_tabs();
        self.follow_repo(cx);
        self.select_review_head(cx);
        cx.emit(AppEvent::Snapshot);
        cx.emit(AppEvent::Navigation);
        cx.notify();
    }

    /// Bring a repo tab's content up: open fresh when it has no snapshot,
    /// or quietly re-sync a tab that already has one so a missed watcher
    /// beat cannot leave stale state on screen.
    pub(super) fn ensure_tab_loaded(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(tab) = self.tab_by_id(id) else {
            return;
        };
        // A restored tab already has a path while its first open runs.
        // Cycling back to it must not launch a second scan.
        if tab.opening.is_some() {
            return;
        }
        let Some(path) = tab.path.clone() else {
            return;
        };
        if tab.snapshot.is_some() {
            self.bg(cx, move |host| {
                let _ = host.refresh_snapshot(&path);
            })
            .detach();
        } else {
            self.open_repo_into(id, path, cx).detach();
        }
    }

    pub fn activate_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        if self.active_id == id {
            return;
        }
        self.switch_to_tab(id, cx);
        self.ensure_tab_loaded(id, cx);
    }

    pub fn is_demo(&self, path: &str) -> bool {
        self.demo
            .as_ref()
            .is_some_and(|demo| demo.contains(path.as_ref()))
    }

    pub fn review_dir(&self, path: &str) -> &std::path::Path {
        match &self.demo {
            Some(demo) if demo.contains(path.as_ref()) => demo.data_dir(),
            _ => self.store.dir(),
        }
    }

    pub fn try_demo(&mut self, cx: &mut Context<Self>) {
        if let Some(demo) = &self.demo {
            self.open_repo_at(demo.path().to_string_lossy().into_owned(), cx);
            return;
        }
        if self.preparing_demo {
            return;
        }
        self.preparing_demo = true;
        cx.notify();
        let job = self.bg(cx, |_| jiji_core::jj::DemoRepo::create());
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.preparing_demo = false;
                match result {
                    Ok(demo) => {
                        let path = demo.path().to_string_lossy().into_owned();
                        this.demo = Some(demo);
                        this.open_repo_at(path, cx);
                    }
                    Err(error) => this.set_error(error.to_string(), cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn new_tab(&mut self, cx: &mut Context<Self>) {
        let id = self.create_tab(None, None);
        self.switch_to_tab(id, cx);
    }

    /// Close a tab; its host session drops (the watcher stops, a live
    /// auto-land job for the repo detaches into its resumable record). The
    /// last tab never closes into nothing — it gives way to an empty tab,
    /// except a lone empty tab, which just stays.
    pub fn close_tab(&mut self, id: u64, cx: &mut Context<Self>) {
        if self
            .tabs
            .iter()
            .any(|tab| tab.id == id && !tab.ui.file_drafts.is_empty())
        {
            if let Some(window) = self.window {
                super::drafts::close_tab(window, id, cx);
            }
            return;
        }
        self.close_tab_now(id, cx);
    }

    pub(super) fn close_tab_now(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(ix) = self.tabs.iter().position(|tab| tab.id == id) else {
            return;
        };
        if self.tabs.len() == 1 && self.tabs[ix].path.is_none() {
            return;
        }
        let was_active = self.active_id == id;
        let tab = self.tabs.remove(ix);
        if let Some(path) = tab.path {
            self.closed.retain(|closed| closed.path != path);
            if !is_remote(&path) {
                self.closed.push(ClosedTab { path: path.clone() });
            }
            if self.closed.len() > MAX_CLOSED {
                self.closed.remove(0);
            }
            self.bg(cx, move |host| host.close_repo(&path)).detach();
        }
        if self.tabs.is_empty() {
            self.create_tab(None, None);
        }
        if was_active {
            let neighbor = self.tabs[ix.min(self.tabs.len() - 1)].id;
            self.active_id = 0;
            self.switch_to_tab(neighbor, cx);
            self.ensure_tab_loaded(neighbor, cx);
        }
        self.persist_tabs();
        cx.notify();
    }

    pub fn close_active_tab(&mut self, cx: &mut Context<Self>) {
        self.close_tab(self.active_id, cx);
    }

    /// The label of the closed tab ⌘⇧T would reopen.
    pub fn reopenable_tab(&self) -> Option<String> {
        self.closed
            .iter()
            .rev()
            .find(|closed| {
                !self
                    .tabs
                    .iter()
                    .any(|tab| tab.path.as_deref() == Some(&closed.path))
            })
            .map(|closed| tab_label(None, Some(&closed.path)))
    }

    /// Bring back the most recently closed repo tab (⌘⇧T), newest first
    /// on repeat — skipping repos reopened another way meanwhile.
    pub fn reopen_closed_tab(&mut self, cx: &mut Context<Self>) {
        while let Some(closed) = self.closed.pop() {
            let open = self
                .tabs
                .iter()
                .any(|tab| tab.path.as_deref() == Some(&closed.path));
            if !open {
                self.open_repo_at(closed.path, cx);
                return;
            }
        }
    }

    /// Cycle the active tab (⌃Tab / ⌘⇧] with +1, reversed with -1).
    pub fn cycle_tab(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.tabs.len() as isize;
        if count < 2 {
            return;
        }
        let Some(ix) = self.tabs.iter().position(|tab| tab.id == self.active_id) else {
            return;
        };
        let next = (ix as isize + delta).rem_euclid(count) as usize;
        let id = self.tabs[next].id;
        self.prepare_tab(id, cx);
        self.activate_tab(id, cx);
    }

    pub fn open_review(&mut self, path: &str, commit: String, cx: &mut Context<Self>) {
        self.open_target(path, commit, None, cx);
    }

    pub fn open_target(
        &mut self,
        path: &str,
        commit: String,
        intent: Option<super::UiIntent>,
        cx: &mut Context<Self>,
    ) {
        if !is_remote(path) && !std::path::Path::new(path).join(".jj").is_dir() {
            self.set_error(format!("No workspace found at {path}"), cx);
            return;
        }
        self.open_repo_at(path.to_owned(), cx);
        self.tab_mut().ui.opening_commit = Some((commit, intent));
        self.select_review_head(cx);
    }

    fn select_review_head(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot().cloned() else {
            return;
        };
        let Some((head, intent)) = self.tab_mut().ui.opening_commit.take() else {
            return;
        };
        let find = |s: &RepoSnapshot, head: &str| {
            s.nodes
                .iter()
                .find(|n| head == n.id || head.starts_with(&n.commit_id))
                .map(|n| n.id.clone())
        };
        if let Some(id) = find(&snapshot, &head) {
            self.jump_to_change(&id, cx);
            if let Some(intent) = intent {
                self.send_intent(intent, cx);
            }
            return;
        }
        // A saved or configured filter may omit a review from a fork.
        let view = SnapshotView::Custom {
            revset: format!("@ | {head}"),
        };
        let applied = self.set_snapshot_view(view, false, cx);
        cx.spawn(async move |this, cx| {
            let result = applied.await;
            let _ = this.update(cx, |this, cx| {
                if this.repo_path().as_ref() != Some(&snapshot.repo_path) {
                    return;
                }
                if let Err(error) = result {
                    this.set_error(error.message, cx);
                } else if let Some(id) = this.snapshot().and_then(|s| find(s, &head)) {
                    this.jump_to_change(&id, cx);
                    if let Some(intent) = intent {
                        this.send_intent(intent, cx);
                    }
                }
            });
        })
        .detach();
    }

    /// A removed workspace must never fall back to an enclosing repository.
    pub fn open_workspace(&mut self, path: &str, cx: &mut Context<Self>) {
        if !is_remote(path) && std::path::Path::new(path).join(".jj").is_dir() {
            self.open_repo_at(path.to_owned(), cx);
        } else {
            self.set_error(format!("No workspace found at {path}"), cx);
        }
    }

    /// Open a repo somewhere sensible: the tab that already shows it (or is
    /// already opening it), the active tab while it is free, or a new tab.
    ///
    /// Opens land later, so several can be asked for before the first does
    /// (two folders opened together from Finder). A tab an open is headed
    /// for counts as taken: each open gets a tab of its own.
    pub fn open_repo_at(&mut self, path: String, cx: &mut Context<Self>) {
        let existing = self
            .tabs
            .iter()
            .find(|tab| tab.path.as_deref() == Some(&path) || tab.opening.as_deref() == Some(&path))
            .map(|tab| tab.id);
        if let Some(existing) = existing {
            if self.active_id == existing && self.snapshot().is_none() {
                // Retrying a failed restore from Recents is not a tab switch.
                self.ensure_tab_loaded(existing, cx);
            } else {
                self.activate_tab(existing, cx);
            }
            return;
        }
        let id = if self.tab().is_free() {
            self.active_id
        } else {
            let id = self.create_tab(None, None);
            self.switch_to_tab(id, cx);
            id
        };
        self.open_repo_into(id, path, cx).detach();
    }

    /// Open `path` into a tab. The tab can lose the screen, or close,
    /// while the open is in flight: everything after the open names the
    /// opened repo explicitly instead of trusting whichever tab is active
    /// by then.
    fn open_repo_into(&mut self, tab_id: u64, path: String, cx: &mut Context<Self>) -> Task<()> {
        let Some(tab) = self.tab_by_id(tab_id) else {
            return Task::ready(());
        };
        let restored = tab.path.is_some();
        tab.opening = Some(path.clone());
        tab.ui.opening_commit = None;
        tab.opening_preview = None;
        tab.ui.error = None;
        let background = restored && self.active_id != tab_id;
        if !background {
            cx.notify();
        }
        let view = if self.is_demo(&path) {
            Some(SnapshotView::default())
        } else {
            self.store.preferred_view(&path)
        };
        if !background && !is_remote(&path) {
            self.preview_slow_open(tab_id, path.clone(), view.clone(), cx);
        }
        // On launch or a restored tab's first activation, the main thread
        // can still be building the window or handling the switch. Start
        // the first diff on the worker without holding up the graph.
        let prepare = (restored || self.window.is_none())
            && !is_remote(&path)
            && (!background || self.diffs.room_for_restore(0));
        let (kind, priority) = if background {
            (ReadKind::Restore, Priority::Low)
        } else {
            (ReadKind::Selected, Priority::Medium)
        };
        let host = self.host.clone();
        let executor = cx.background_executor().clone();
        let opened = cx.background_executor().spawn_with_priority(priority, {
            let path = path.clone();
            async move {
                crate::headless::timing("open", "-", tab_id as usize);
                // Leave plain Git setup and errors for an explicit visit.
                let result = if background && !std::path::Path::new(&path).join(".jj").is_dir() {
                    Err(crate::host::CommandError::new(
                        "missing",
                        "Workspace unavailable",
                    ))
                } else {
                    host.open_repo_with(&path, view.as_ref())
                };
                crate::headless::timing("opened", "-", tab_id as usize);
                let preview = if prepare {
                    result
                        .as_deref()
                        .ok()
                        .and_then(super::DiffKey::working_copy)
                        .map(|key| {
                            let read = key.read(host.clone(), &executor, kind);
                            (key, read)
                        })
                } else {
                    None
                };
                (result, preview)
            }
        });
        cx.spawn(async move |this, cx| {
            let (result, preview) = opened.await;
            let tracked = this.update(cx, |this, cx| {
                // Several folders can open together. Keep the work we
                // started even if a sibling now has the screen.
                let tracked = preview
                    .filter(|_| {
                        this.tab_by_id(tab_id)
                            .is_some_and(|tab| tab.opening.as_ref() == Some(&path))
                    })
                    .map(|(key, read)| this.track_diff(key, read, kind, cx));
                if result.is_err() && is_remote(&path) {
                    this.bg(cx, move |host| host.close_repo(&path)).detach();
                }
                this.finish_open(tab_id, result, cx);
                tracked
            });
            // Let the restore queue wait for the diff as well as the
            // graph. Foreground callers detach this task.
            if let Ok(Some(read)) = tracked {
                read.await;
            }
        })
    }

    /// Start the real refresh first. Only pay for the parallel recorded
    /// read if the foreground tab is still waiting after a frame.
    fn preview_slow_open(
        &self,
        tab_id: u64,
        path: String,
        view: Option<SnapshotView>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(std::time::Duration::from_millis(12))
                .await;
            let Ok(Some(host)) = this.read_with(cx, |this, _| {
                let tab = this.tab();
                (tab.id == tab_id && tab.opening.as_ref() == Some(&path) && tab.snapshot.is_none())
                    .then(|| this.host.clone())
            }) else {
                return;
            };
            let dir = path.clone();
            let Ok(preview) = cx
                .background_spawn(async move {
                    host.backend_for(&dir)
                        .graph_snapshot(std::path::Path::new(&dir), view.as_ref(), 0, false)
                        .map(Arc::new)
                })
                .await
            else {
                return;
            };
            let _ = this.update(cx, |this, cx| {
                this.show_recorded(tab_id, &path, preview, cx)
            });
        })
        .detach();
    }

    fn show_recorded(
        &mut self,
        tab_id: u64,
        path: &str,
        preview: Arc<RepoSnapshot>,
        cx: &mut Context<Self>,
    ) {
        if self.active_id != tab_id {
            return;
        }
        let tab = self.tab_mut();
        if tab.opening.as_deref() != Some(path) || tab.snapshot.is_some() {
            return;
        }
        tab.opening_preview = Some(preview.clone());
        // The full comparison key includes the recorded operation. Unsaved
        // edits found by refresh will request a different key.
        if let Some(key) = super::DiffKey::working_copy(&preview) {
            self.prefetch_diff(key, cx);
        }
        cx.notify();
    }

    pub(super) fn finish_open(
        &mut self,
        tab_id: u64,
        result: HostResult<Arc<RepoSnapshot>>,
        cx: &mut Context<Self>,
    ) {
        let active = self.active_id == tab_id;
        let tab = self.tab_by_id(tab_id);
        let background = !active && tab.as_ref().is_some_and(|tab| tab.path.is_some());
        if let Some(tab) = tab {
            tab.opening_preview = None;
        }
        let snapshot = match result {
            Ok(snapshot) => snapshot,
            Err(error) => {
                let Some(tab) = self.tab_by_id(tab_id) else {
                    return;
                };
                // Retry on activation, when a setup prompt or an error
                // belongs to the tab the user is looking at.
                if background {
                    tab.opening = None;
                    return;
                }
                tab.ui.error = Some(error.clone());
                if error.code == "git_repo_without_jj" {
                    if let Some(root) = error.path.clone() {
                        // Still this folder's tab while the offer is up.
                        cx.notify();
                        self.offer_jj_setup(tab_id, root, cx);
                        return;
                    }
                }
                tab.opening = None;
                cx.notify();
                return;
            }
        };
        let repo_path = snapshot.repo_path.clone();
        if !self.tabs.iter().any(|tab| tab.id == tab_id) {
            // Closed mid-open: the session the host just started has no
            // tab to feed, so drop it — unless another tab holds the repo.
            if self.tab_for_path(&repo_path).is_none() {
                self.bg(cx, move |host| host.close_repo(&repo_path))
                    .detach();
            }
            return;
        }
        // The watcher starts before the opener delivers its first diff.
        // A later snapshot may have reached the tab while we were waiting.
        let snapshot = self.host.snapshot_for(&repo_path).unwrap_or(snapshot);
        // The requested path may be an alias of the canonical root of a
        // repo already open in another tab — fold into that tab instead of
        // showing the same repo twice.
        let dupe = self
            .tabs
            .iter()
            .find(|tab| tab.id != tab_id && tab.path.as_deref() == Some(&repo_path))
            .map(|tab| tab.id);
        if let Some(dupe) = dupe {
            let was_active = self.active_id == tab_id;
            self.tabs.retain(|tab| tab.id != tab_id);
            if was_active {
                self.active_id = 0;
                self.switch_to_tab(dupe, cx);
            }
            self.apply_snapshot(snapshot, cx);
            self.persist_tabs();
            cx.notify();
            return;
        }
        if let Some(tab) = self.tab_by_id(tab_id) {
            tab.path = Some(repo_path.clone());
            tab.opening = None;
            tab.ui.section = Section::Workbench;
        }
        self.apply_snapshot(snapshot.clone(), cx);
        if background {
            // No change to the active tab, the saved order or Recents.
            return;
        }
        self.persist_tabs();
        if is_remote(&repo_path) {
            if let Some(c) = self.host.remote.get(&repo_path) {
                self.store.remember_remote(c.endpoint().clone());
            }
            self.watch_remote(&repo_path, cx);
            cx.notify();
            return;
        }
        if self.is_demo(&repo_path) {
            cx.notify();
            return;
        }
        let project = snapshot
            .workspaces
            .iter()
            .find(|w| w.is_default)
            .and_then(|w| w.path.clone());
        let recent = self
            .store
            .remember_repo(&repo_path, &snapshot.repo_name, project);
        self.update_recents(recent, cx);

        if self.active_id == tab_id && self.ui().opening_commit.is_some() {
            self.select_review_head(cx);
            return;
        }

        // A subdirectory or symlink can acquire a canonical path with
        // its own preference only after the background open.
        let Some(lens) = self.store.preferred_view(&repo_path) else {
            return;
        };
        if lens != snapshot.view {
            let applied = self.set_view_for(repo_path.clone(), lens, false, cx);
            cx.spawn(async move |this, cx| {
                if applied.await.is_err() {
                    let _ = this.update(cx, |this, _| {
                        this.store
                            .set_repo_view(&repo_path, &SnapshotView::Workstreams);
                    });
                }
            })
            .detach();
        }
    }

    /// A plain Git repository: offer to set jj up in it, the way `jj git
    /// init --colocate` does, then open it. Nothing touches the folder
    /// unless the user says yes; declining leaves the refusal in the
    /// status bar. The tab stays the folder's (`opening`) until the answer
    /// is in, so nothing else opens into it meanwhile.
    pub(super) fn offer_jj_setup(&mut self, tab_id: u64, git_root: String, cx: &mut Context<Self>) {
        let Some(window) = self.window else {
            self.stop_opening(tab_id, cx);
            return;
        };
        let name = git_root
            .rsplit(['/', '\\'])
            .find(|segment| !segment.is_empty())
            .unwrap_or(&git_root)
            .to_owned();
        let detail = format!(
            "{git_root} is a Git repository without jj.\n\nJiji can set jj up here the way \
             `jj git init --colocate` does: a .jj folder next to .git, with your branches \
             imported as bookmarks. Git keeps working alongside it."
        );
        let answer = cx.update_window(window, |_, window, cx| {
            window.prompt(
                PromptLevel::Info,
                &format!("Set up jj in \u{201c}{name}\u{201d}?"),
                Some(&detail),
                &["Set up jj", "Cancel"],
                cx,
            )
        });
        let Ok(answer) = answer else {
            self.stop_opening(tab_id, cx);
            return;
        };
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                let _ = this.update(cx, |this, cx| this.stop_opening(tab_id, cx));
                return;
            }
            let Ok(init) = this.update(cx, |this, cx| {
                if let Some(tab) = this.tab_by_id(tab_id) {
                    tab.ui.error = None;
                }
                cx.notify();
                this.bg(cx, move |host| host.init_jj_repo(&git_root))
            }) else {
                return;
            };
            let result = init.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(root) => this.open_repo_into(tab_id, root, cx).detach(),
                Err(error) => {
                    if let Some(tab) = this.tab_by_id(tab_id) {
                        tab.opening = None;
                        tab.ui.error = Some(error);
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// An open that will not land after all: its tab is free again.
    fn stop_opening(&mut self, tab_id: u64, cx: &mut Context<Self>) {
        if let Some(tab) = self.tab_by_id(tab_id) {
            tab.opening = None;
            cx.notify();
        }
    }

    fn update_recents(&mut self, recent: Vec<crate::store::RecentRepo>, cx: &mut Context<Self>) {
        let same = self.recent_repos.len() == recent.len()
            && self
                .recent_repos
                .iter()
                .zip(&recent)
                .all(|(a, b)| a.name == b.name && a.path == b.path && a.pinned == b.pinned);
        if !same {
            crate::windows::sync_dock(&recent, cx);
        }
        self.recent_repos = recent;
        super::windows::others(cx, |m, cx| {
            m.recent_repos = m.store.recent_repos();
            cx.notify();
        });
        cx.notify();
    }

    pub fn toggle_pin(&mut self, path: &str, cx: &mut Context<Self>) {
        let recent = self.store.toggle_pin(path);
        self.update_recents(recent, cx);
    }

    /// Remove a repo from the recents list (the welcome screen's ×).
    pub fn forget_recent_repo(&mut self, path: &str, cx: &mut Context<Self>) {
        let recent = self.store.forget_repo(path);
        self.update_recents(recent, cx);
    }

    /// The open dialog: a folder, opened like any other route.
    pub fn choose_repo(&mut self, cx: &mut Context<Self>) {
        if crate::headless::allow_launch().is_err() {
            return;
        }
        let picked = cx.prompt_for_paths(gpui::PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = picked.await {
                if let Some(path) = paths.into_iter().next() {
                    let root = cx
                        .background_spawn(async move {
                            crate::host::resolve_open_path(&path.to_string_lossy())
                        })
                        .await;
                    let _ = this.update(cx, |this, cx| this.open_repo_at(root, cx));
                }
            }
        })
        .detach();
    }

    /// Folders dropped on the window (or handed over by the `jiji`
    /// launcher) open like picks from the dialog, one tab each.
    pub fn open_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        for path in paths {
            // Several files from one checkout should share the first open
            // even while its snapshot is still being built.
            let root = crate::host::resolve_open_path(&path.to_string_lossy());
            self.open_repo_at(root, cx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{git_repo, install, jj_repo, scratch};
    use gpui::TestAppContext;

    /// Where each tab's open in flight is headed, in strip order.
    fn headed(model: &AppModel) -> Vec<Option<String>> {
        model.tabs.iter().map(|tab| tab.opening.clone()).collect()
    }

    /// The repo each tab shows, in strip order.
    fn shown(model: &AppModel) -> Vec<Option<String>> {
        model.tabs.iter().map(|tab| tab.path.clone()).collect()
    }

    fn open(model: &gpui::Entity<AppModel>, paths: &[&String], cx: &mut TestAppContext) {
        let paths = paths.iter().map(PathBuf::from).collect();
        model.update(cx, |model, cx| model.open_paths(paths, cx));
    }

    #[gpui::test]
    fn a_recorded_preview_never_becomes_a_live_snapshot_or_replaces_the_open(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("open-preview");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let preview = Arc::new(jiji_core::mock::mock_snapshot(std::path::Path::new(&repo)));
        model.update(cx, |m, cx| {
            let id = m.active_id;
            m.tab_mut().opening = Some(repo.clone());
            m.show_recorded(id, "elsewhere", preview.clone(), cx);
            assert!(m.tab().opening_preview.is_none());
            m.show_recorded(id, &repo, preview.clone(), cx);
            assert!(m.tab().opening_preview.is_some());
            assert!(m.snapshot().is_none() && m.repo_path().is_none());
            let live = Arc::new((*preview).clone());
            m.finish_open(id, Ok(live.clone()), cx);
            m.show_recorded(id, &repo, preview, cx);
            assert!(m.tab().opening_preview.is_none());
            assert!(Arc::ptr_eq(m.snapshot().unwrap(), &live));
        });
    }

    #[gpui::test]
    fn a_late_open_cannot_roll_back_a_newer_watcher_snapshot(cx: &mut TestAppContext) {
        let dir = scratch("tabs-open-race");
        let model = install(&dir, cx);
        let repo = jj_repo(&dir, "repo");
        model.update(cx, |m, cx| {
            let tab = m.active_id;
            m.tab_mut().path = Some(repo.clone());
            m.tab_mut().opening = Some(repo.clone());
            let initial = m.host.open_repo(&repo).unwrap();
            std::fs::write(PathBuf::from(&repo).join("fresh.txt"), "new\n").unwrap();
            let fresh = m.host.refresh_snapshot(&repo).unwrap();
            assert!(!Arc::ptr_eq(&initial, &fresh));
            // The event queue beats delivery of the opener's first diff.
            m.apply_snapshot(fresh.clone(), cx);
            m.finish_open(tab, Ok(initial), cx);
            assert!(Arc::ptr_eq(m.snapshot().unwrap(), &fresh));
            assert!(m.tab().opening.is_none());
        });
    }

    #[gpui::test]
    fn the_sample_lasts_for_the_session_without_replacing_saved_tabs(cx: &mut TestAppContext) {
        let dir = scratch("tabs-sample");
        let model = install(&dir, cx);
        let real = jj_repo(&dir, "real");
        open(&model, &[&real], cx);
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            m.try_demo(cx);
            m.try_demo(cx);
        });
        cx.run_until_parked();
        let demo = model.read_with(cx, |m, _| {
            assert_eq!(m.tabs.len(), 2);
            assert_eq!(m.store.tabs().repos.len(), 1);
            assert_eq!(m.recent_repos.len(), 1);
            let path = m.repo_path().unwrap();
            assert_ne!(m.review_dir(&path), m.store.dir());
            assert_eq!(m.review_dir(&real), m.store.dir());
            assert!(m.is_demo(&path));
            assert!(m.snapshot().unwrap().git_remotes.is_empty());
            path
        });
        model.update(cx, |m, cx| m.close_active_tab(cx));
        cx.run_until_parked();
        model.update(cx, |m, cx| m.try_demo(cx));
        cx.run_until_parked();
        assert_eq!(model.read_with(cx, |m, _| m.repo_path()), Some(demo));
    }

    fn saved_tabs(dir: &std::path::Path, paths: &[&String], active: usize) {
        use crate::store::{PersistedRepo, PersistedTabs, Store};
        let repos = paths
            .iter()
            .map(|path| PersistedRepo {
                path: (*path).clone(),
                name: String::new(),
            })
            .collect();
        Store::at(dir.join("data")).set_tabs(&PersistedTabs { repos, active });
    }

    #[gpui::test]
    fn restore_skips_closed_tabs_and_leaves_errors_for_activation(cx: &mut TestAppContext) {
        let dir = scratch("tabs-restore-closed");
        let current = jj_repo(&dir, "current");
        let closed = jj_repo(&dir, "closed");
        let plain = git_repo(&dir, "plain");
        let missing = dir.join("missing").to_string_lossy().into_owned();
        saved_tabs(&dir, &[&current, &closed, &plain, &missing], 0);
        let model = install(&dir, cx);
        cx.add_window(crate::shell::Shell::new);
        model.update(cx, |m, cx| m.close_tab(m.tabs[1].id, cx));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        model.update(cx, |m, cx| {
            assert!(m.host.snapshot_for(&closed).is_none());
            assert_eq!(m.repo_path(), Some(current));
            assert_eq!(headed(m), [None, None, None]);
            assert!(m.tabs.iter().all(|tab| tab.ui.error.is_none()));
            m.open_repo_at(missing, cx);
        });
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.ui().error.is_some()));
        model.update(cx, |m, cx| m.open_repo_at(plain, cx));
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Cancel");
    }

    #[gpui::test]
    fn a_missing_workspace_never_restores_its_enclosing_repo(cx: &mut TestAppContext) {
        let dir = scratch("tabs-missing-workspace");
        let outer = jj_repo(&dir, "outer");
        // Removing a workspace can leave its directory behind.
        let child = PathBuf::from(&outer).join("former-workspace");
        std::fs::create_dir(&child).unwrap();
        let child = child.to_string_lossy().into_owned();
        saved_tabs(&dir, &[&child], 0);
        let model = install(&dir, cx);
        cx.add_window(crate::shell::Shell::new);
        cx.run_until_parked();
        model.read_with(cx, |m, _| {
            assert_eq!(m.repo_path(), Some(child.clone()));
            assert!(m.snapshot().is_none());
            assert!(m.host.snapshot_for(&outer).is_none());
            assert!(m.ui().error.as_ref().unwrap().message.contains(&child));
            assert!(m.recent_repos.is_empty());
        });
        assert!(!cx.has_pending_prompt());

        // Explicitly dropping that same subfolder still discovers the repo.
        open(&model, &[&child], cx);
        cx.run_until_parked();
        model.read_with(cx, |m, _| {
            assert_eq!(m.snapshot().unwrap().repo_path, outer)
        });
    }

    #[gpui::test]
    fn an_unavailable_active_tab_can_be_retried_in_place(cx: &mut TestAppContext) {
        let dir = scratch("tabs-retry");
        let path = dir.join("repo").to_string_lossy().into_owned();
        saved_tabs(&dir, &[&path], 0);
        let model = install(&dir, cx);
        cx.run_until_parked();
        assert!(model.read_with(cx, |m, _| m.ui().error.is_some()));
        let repo = jj_repo(&dir, "repo");
        model.update(cx, |m, cx| m.open_repo_at(repo.clone(), cx));
        cx.run_until_parked();
        model.read_with(cx, |m, _| {
            assert!(m.ui().error.is_none());
            assert_eq!(m.snapshot().unwrap().repo_path, repo);
            assert_eq!(m.tabs.len(), 1);
        });
    }

    #[gpui::test]
    fn restored_tabs_are_ready_without_stealing_focus_or_recency(cx: &mut TestAppContext) {
        use std::path::Path;
        let dir = scratch("tabs-restore");
        let alpha = jj_repo(&dir, "alpha");
        let beta = jj_repo(&dir, "beta");
        for i in 0..12 {
            std::fs::write(Path::new(&alpha).join(format!("{i}.txt")), "hello\n").unwrap();
        }
        saved_tabs(&dir, &[&alpha, &beta], 1);
        let model = install(&dir, cx);
        model.read_with(cx, |m, _| {
            assert_eq!(m.tab().opening.as_ref(), Some(&beta));
            assert!(m.tabs[0].opening.is_none());
        });
        let window = cx.add_window(crate::shell::Shell::new);
        cx.run_until_parked();
        model.update(cx, |m, _| {
            assert!(m.snapshot().is_some());
            let snapshot = m.tabs[0].snapshot.as_deref().expect("background graph");
            let key = crate::app::DiffKey::working_copy(snapshot).unwrap();
            let prepared = m.diffs.get(&key).unwrap();
            assert!(matches!(
                prepared.diff().files[1].content,
                jiji_core::snapshot::FileDiffContent::Text { .. }
            ));
            assert_eq!(m.repo_path(), Some(beta.clone()));
            assert_eq!(m.store.tabs().active, 1);
            assert_eq!(m.recent_repos.len(), 1);
            assert_eq!(m.recent_repos[0].path, beta);
        });
        crate::testing::press(window.into(), "ctrl-tab", cx);
        assert_eq!(model.read_with(cx, |m, _| m.repo_path()), Some(alpha));
    }

    #[gpui::test]
    fn a_first_visit_follows_the_latest_working_copy_then_keeps_the_selection(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("tabs-first-visit");
        let (model, path) = crate::testing::install_mock(&dir, cx);
        let mut snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&path));
        model.update(cx, |m, cx| {
            let home = m.active_id;
            let id = m.create_tab(Some(path), None);
            m.apply_snapshot(Arc::new(snapshot.clone()), cx);
            // A watcher sees a new working copy before the first visit.
            let old = std::mem::replace(&mut snapshot.working_copy, "mvkortsq".into());
            m.apply_snapshot(Arc::new(snapshot.clone()), cx);
            m.switch_to_tab(id, cx);
            assert_eq!(m.ui().selected_node.as_deref(), Some("mvkortsq"));
            m.select_node(Some(old.clone()), cx);
            m.switch_to_tab(home, cx);
            m.apply_snapshot(Arc::new(snapshot), cx);
            m.switch_to_tab(id, cx);
            assert_eq!(m.ui().selected_node.as_ref(), Some(&old));
        });
    }

    #[gpui::test]
    fn cycling_back_to_a_restored_tab_keeps_the_pending_open(cx: &mut TestAppContext) {
        let dir = scratch("tabs-opening");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        model.update(cx, |m, cx| {
            let id = m.create_tab(Some(repo.clone()), None);
            m.open_review(&repo, "target".into(), cx);
            assert_eq!(m.active_id, id);
            assert!(m.tab().opening.is_some());
            m.cycle_tab(1, cx);
            m.cycle_tab(1, cx);
            // Starting over would also clear the requested review target.
            assert_eq!(m.active_id, id);
            assert_eq!(
                m.ui().opening_commit.as_ref().map(|(id, _)| id.as_str()),
                Some("target")
            );
        });
    }

    #[gpui::test]
    fn folders_opened_together_get_a_tab_each(cx: &mut TestAppContext) {
        let dir = scratch("tabs-together");
        let model = install(&dir, cx);
        let (alpha, beta) = (jj_repo(&dir, "alpha"), jj_repo(&dir, "beta"));

        // Neither open has landed when the second is asked for: the first
        // already holds the empty tab the app started on.
        open(&model, &[&alpha, &beta], cx);
        model.read_with(cx, |model, _| {
            assert_eq!(headed(model), [Some(alpha.clone()), Some(beta.clone())]);
        });

        cx.run_until_parked();
        model.update(cx, |model, _| {
            assert_eq!(shown(model), [Some(alpha.clone()), Some(beta.clone())]);
            assert_eq!(headed(model), [None, None]);
            // The last one asked for has the screen.
            assert_eq!(model.tab().path, Some(beta.clone()));
            assert_eq!(model.store.tabs().repos.len(), 2);
            assert_eq!(model.recent_repos.len(), 2);
            // Both launch reads started before the window opened. The
            // first tab should not need another read when we switch back.
            for tab in &model.tabs {
                let key =
                    crate::app::DiffKey::working_copy(tab.snapshot.as_ref().unwrap()).unwrap();
                assert!(model.diffs.get(&key).is_some());
            }
        });
    }

    #[gpui::test]
    fn a_folder_asked_for_twice_opens_once_and_a_failed_open_frees_its_tab(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("tabs-twice");
        let model = install(&dir, cx);
        let name = |name: &str| dir.join(name).to_string_lossy().into_owned();
        let (missing, other) = (name("missing"), name("other"));

        // Still on its way: the second ask goes to the tab it is headed for.
        open(&model, &[&missing, &other, &missing], cx);
        model.read_with(cx, |model, _| {
            assert_eq!(headed(model), [Some(missing.clone()), Some(other.clone())]);
            assert_eq!(model.tab().opening, Some(missing.clone()));
        });

        // Nothing is at either path, so both opens fail, each in its own
        // tab, which is then free for the next open.
        cx.run_until_parked();
        let third = name("third");
        model.read_with(cx, |model, _| {
            assert_eq!(headed(model), [None, None]);
            assert!(model.tabs.iter().all(|tab| tab.ui.error.is_some()));
        });
        open(&model, &[&third], cx);
        model.read_with(cx, |model, _| {
            assert_eq!(headed(model), [Some(third.clone()), None])
        });
        cx.run_until_parked();
    }

    /// A plain Git folder asked for, up to the point where the app is
    /// offering to set jj up in it.
    fn offered(
        name: &str,
        cx: &mut TestAppContext,
    ) -> (gpui::Entity<AppModel>, crate::testing::Scratch, String) {
        let dir = scratch(name);
        let model = install(&dir, cx);
        // The offer is a question asked on the app's window.
        cx.add_window(crate::shell::Shell::new);
        let plain = git_repo(&dir, "plain");
        open(&model, &[&plain], cx);
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        (model, dir, plain)
    }

    #[gpui::test]
    fn a_folder_being_offered_jj_setup_keeps_its_tab(cx: &mut TestAppContext) {
        let (model, dir, plain) = offered("tabs-offer-accept", cx);

        // While the question is up, another repo arrives: it must not
        // take the tab the offer is about.
        let other = jj_repo(&dir, "other");
        open(&model, &[&other], cx);
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert_eq!(headed(model), [Some(plain.clone()), None]);
            assert_eq!(shown(model), [None, Some(other.clone())]);
        });

        cx.simulate_prompt_answer("Set up jj");
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert_eq!(shown(model), [Some(plain.clone()), Some(other.clone())]);
            assert_eq!(headed(model), [None, None]);
        });
    }

    #[gpui::test]
    fn declining_jj_setup_frees_the_tab_and_keeps_the_refusal(cx: &mut TestAppContext) {
        let (model, _dir, plain) = offered("tabs-offer-decline", cx);

        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert_eq!((shown(model), headed(model)), (vec![None], vec![None]));
            assert!(model.tab().ui.error.is_some());
            assert!(!std::path::Path::new(&plain).join(".jj").exists());
        });
    }

    #[gpui::test]
    fn opening_a_file_in_a_nested_git_repo_offers_setup_in_that_repo(cx: &mut TestAppContext) {
        let dir = scratch("tabs-nested-checkout");
        let model = install(&dir, cx);
        cx.add_window(crate::shell::Shell::new);
        let outer = jj_repo(&dir, "outer");
        let inner = git_repo(std::path::Path::new(&outer), "inner");
        let file = PathBuf::from(&inner).join("notes.txt");
        std::fs::write(&file, "hello").unwrap();
        model.update(cx, |model, cx| model.open_paths(vec![file], cx));
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        cx.simulate_prompt_answer("Set up jj");
        cx.run_until_parked();
        model.read_with(cx, |model, _| assert_eq!(shown(model), [Some(inner)]));
    }

    #[gpui::test]
    fn setup_never_moves_to_a_parent_if_the_confirmed_checkout_disappears(cx: &mut TestAppContext) {
        let dir = scratch("tabs-setup-moved");
        let model = install(&dir, cx);
        cx.add_window(crate::shell::Shell::new);
        let outer = PathBuf::from(git_repo(&dir, "outer"));
        let inner = git_repo(&outer, "inner");
        open(&model, &[&inner], cx);
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        std::fs::rename(&inner, dir.join("moved")).unwrap();
        cx.simulate_prompt_answer("Set up jj");
        cx.run_until_parked();
        assert!(!outer.join(".jj").exists());
        model.read_with(cx, |m, _| {
            assert!(m.ui().error.is_some());
            assert_eq!(headed(m), [None]);
            assert_eq!(shown(m), [None]);
        });
    }

    #[gpui::test]
    fn opening_a_missing_folder_inside_a_repo_reports_the_missing_folder(cx: &mut TestAppContext) {
        let dir = scratch("tabs-missing-folder");
        let model = install(&dir, cx);
        let outer = jj_repo(&dir, "outer");
        let gone = PathBuf::from(outer).join("gone");
        model.update(cx, |model, cx| model.open_paths(vec![gone.clone()], cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert_eq!(shown(model), [None]);
            assert!(model
                .ui()
                .error
                .as_ref()
                .unwrap()
                .message
                .contains(gone.to_str().unwrap()));
        });
    }

    #[test]
    fn tab_labels_fall_back_to_the_path_then_a_placeholder() {
        assert_eq!(tab_label(Some("jiji"), Some("/x/y")), "jiji");
        assert_eq!(tab_label(None, Some("/work/api/")), "api");
        assert_eq!(tab_label(Some(""), None), "New Tab");
    }

    #[test]
    fn same_named_repos_gain_the_shortest_distinguishing_parents() {
        let titles = tab_titles(&[
            (1, Some("api"), Some("/home/me/work/api")),
            (2, Some("api"), Some("/home/me/oss/api")),
            (3, Some("web"), Some("/home/me/work/web")),
            (4, None, None),
        ]);
        assert_eq!(titles[0].1.hint.as_deref(), Some("work"));
        assert_eq!(titles[1].1.hint.as_deref(), Some("oss"));
        assert_eq!(titles[2].1.hint, None);
        assert_eq!(titles[3].1.label, "New Tab");

        // Sharing the immediate parent too: one more level tells them apart.
        let deeper = tab_titles(&[
            (1, Some("api"), Some("/a/x/src/api")),
            (2, Some("api"), Some("/a/y/src/api")),
        ]);
        assert_eq!(deeper[0].1.hint.as_deref(), Some("x/src"));
        assert_eq!(deeper[1].1.hint.as_deref(), Some("y/src"));
    }

    // ── Ported from the Tauri app's actions.test.ts and tabs.test.ts ──

    use jiji_core::snapshot::SnapshotView;

    #[test]
    fn a_repo_right_under_the_root_and_repos_named_alike_tell_apart() {
        let root = tab_titles(&[
            (1, Some("api"), Some("/api")),
            (2, Some("api"), Some("/srv/api")),
        ]);
        assert_eq!(root[0].1.hint.as_deref(), Some("/"));
        assert_eq!(root[1].1.hint.as_deref(), Some("srv"));
        // The repo's own name is what is compared, not its folder's.
        let named = tab_titles(&[
            (1, Some("shared"), Some("/x/one")),
            (2, Some("shared"), Some("/y/two")),
        ]);
        assert_eq!(named[0].1.hint.as_deref(), Some("x"));
        assert_eq!(named[1].1.hint.as_deref(), Some("y"));
    }

    #[gpui::test]
    fn a_kept_lens_goes_to_the_repo_it_was_kept_for_not_the_one_on_screen(cx: &mut TestAppContext) {
        let dir = scratch("tabs-lens-elsewhere");
        let model = install(&dir, cx);
        let (other, fresh) = (jj_repo(&dir, "other"), jj_repo(&dir, "fresh"));
        open(&model, &[&other], cx);
        cx.run_until_parked();
        model.update(cx, |model, _| {
            model.store.set_repo_view(&fresh, &SnapshotView::All)
        });
        open(&model, &[&fresh], cx);
        // Back to the other repo before the open lands.
        let first = model.read_with(cx, |model, _| model.tabs[0].id);
        model.update(cx, |model, cx| model.activate_tab(first, cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            let view = |path: &String| model.host.snapshot_for(path).unwrap().view.clone();
            assert_eq!(view(&fresh), SnapshotView::All);
            assert_eq!(view(&other), SnapshotView::Workstreams);
            assert_eq!(model.repo_path().as_deref(), Some(other.as_str()));
            let tab = model
                .tabs
                .iter()
                .find(|tab| tab.path.as_ref() == Some(&fresh))
                .unwrap();
            assert_eq!(tab.snapshot.as_ref().unwrap().view, SnapshotView::All);
        });
    }

    #[gpui::test]
    fn a_superseded_filter_neither_publishes_nor_persists(cx: &mut TestAppContext) {
        let dir = scratch("tabs-view-order");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        open(&model, &[&repo], cx);
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            m.set_snapshot_view(SnapshotView::All, true, cx).detach();
            m.set_snapshot_view(SnapshotView::Trunk, false, cx).detach();
        });
        cx.run_until_parked();
        model.read_with(cx, |m, _| {
            assert_eq!(m.snapshot().unwrap().view, SnapshotView::Trunk);
            assert_eq!(m.store.repo_view(&repo), SnapshotView::Workstreams);
        });
    }

    #[gpui::test]
    fn a_tab_closed_while_its_repo_opens_leaves_no_session_behind(cx: &mut TestAppContext) {
        let dir = scratch("tabs-closed-mid-open");
        let model = install(&dir, cx);
        let (other, fresh) = (jj_repo(&dir, "other"), jj_repo(&dir, "fresh"));
        open(&model, &[&other], cx);
        cx.run_until_parked();
        open(&model, &[&fresh], cx);
        model.update(cx, |model, cx| model.close_active_tab(cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert_eq!(shown(model), [Some(other.clone())]);
            assert!(model.host.snapshot_for(&fresh).is_none());
        });
    }

    #[gpui::test]
    fn a_lens_outlives_its_tab_closing_before_it_could_be_put_back(cx: &mut TestAppContext) {
        let dir = scratch("tabs-lens-closed");
        let model = install(&dir, cx);
        let fresh = jj_repo(&dir, "fresh");
        model.update(cx, |model, _| {
            model.store.set_repo_view(&fresh, &SnapshotView::Mine)
        });
        // The open lands; before the lens goes back on, the tab closes and
        // its session with it.
        let opened = model.read_with(cx, |model, _| model.host.open_repo(&fresh));
        model.update(cx, |model, cx| {
            let tab = model.active_id;
            model.finish_open(tab, opened, cx);
            model.close_tab(tab, cx);
            model.host.close_repo(&fresh);
        });
        cx.run_until_parked();
        // The refusal was the session's, not the lens's.
        model.read_with(cx, |model, _| {
            assert_eq!(model.store.repo_view(&fresh), SnapshotView::Mine)
        });
    }

    #[gpui::test]
    fn closed_tabs_come_back_newest_first_and_skip_what_was_reopened(cx: &mut TestAppContext) {
        let dir = scratch("tabs-reopen");
        let model = install(&dir, cx);
        let (a, b) = (jj_repo(&dir, "a"), jj_repo(&dir, "b"));
        open(&model, &[&a, &b], cx);
        cx.run_until_parked();
        let ids = model.read_with(cx, |model, _| (model.tabs[0].id, model.tabs[1].id));
        model.update(cx, |model, cx| {
            model.close_tab(ids.1, cx);
            model.close_tab(ids.0, cx);
        });
        cx.run_until_parked();
        model.read_with(cx, |model, _| assert_eq!(shown(model), [None]));
        // The empty tab the last close left takes the repo back.
        model.update(cx, |model, cx| model.reopen_closed_tab(cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| assert_eq!(shown(model), [Some(a.clone())]));
        model.update(cx, |model, cx| model.reopen_closed_tab(cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert_eq!(shown(model), [Some(a.clone()), Some(b.clone())]);
            assert_eq!(model.repo_path().as_deref(), Some(b.as_str()));
            assert!(model.reopenable_tab().is_none());
        });

        // Closed, then one opened again another way: ⌘⇧T passes it by.
        let ids = model.read_with(cx, |model, _| (model.tabs[0].id, model.tabs[1].id));
        model.update(cx, |model, cx| {
            model.close_tab(ids.0, cx);
            model.close_tab(ids.1, cx);
        });
        open(&model, &[&b], cx);
        cx.run_until_parked();
        model.update(cx, |model, cx| model.reopen_closed_tab(cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            let mut paths = shown(model);
            paths.sort();
            assert_eq!(paths, [Some(a.clone()), Some(b.clone())]);
            assert!(model.closed.is_empty());
        });
    }

    #[gpui::test]
    fn a_forgotten_recent_leaves_the_list_and_the_store_at_once(cx: &mut TestAppContext) {
        let dir = scratch("tabs-forget");
        let model = install(&dir, cx);
        let (a, gone) = (jj_repo(&dir, "a"), jj_repo(&dir, "gone"));
        open(&model, &[&gone, &a], cx);
        cx.run_until_parked();
        model.update(cx, |model, cx| model.forget_recent_repo(&gone, cx));
        model.read_with(cx, |model, _| {
            let listed: Vec<&str> = model.recent_repos.iter().map(|r| r.path.as_str()).collect();
            assert_eq!(listed, [a.as_str()]);
            assert_eq!(model.store.recent_repos(), model.recent_repos);
        });
    }

    #[gpui::test]
    fn a_refresh_that_works_clears_what_a_failed_one_left(cx: &mut TestAppContext) {
        let dir = scratch("tabs-refresh-error");
        let model = install(&dir, cx);
        let repo = jj_repo(&dir, "repo");
        open(&model, &[&repo], cx);
        cx.run_until_parked();
        let shown = model.read_with(cx, |model, _| model.snapshot().cloned().unwrap());
        // The repository goes missing for a moment: the refresh fails.
        let (jj, away) = (std::path::Path::new(&repo).join(".jj"), dir.join("jj-away"));
        std::fs::rename(&jj, &away).unwrap();
        model.update(cx, |model, cx| model.refresh_snapshot(cx));
        cx.run_until_parked();
        assert!(model.read_with(cx, |model, _| model.ui().error.is_some()));
        // It is back, and the next refresh finds nothing new: the failure
        // is answered, and the snapshot on screen is the same one.
        std::fs::rename(&away, &jj).unwrap();
        model.update(cx, |model, cx| model.refresh_snapshot(cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            assert_eq!(model.ui().error, None);
            assert!(std::sync::Arc::ptr_eq(model.snapshot().unwrap(), &shown));
        });
    }
}
