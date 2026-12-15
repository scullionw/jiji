//! A page load belongs to one comparison and one navigation request.
//! Counts belong to the comparison and can finish across page changes.

use std::sync::atomic::{AtomicBool, Ordering};

use jiji_core::snapshot::FileDiffContent;

use super::*;
use crate::diff::{model::Expansion, page::Page};
use crate::logic::split::SplitPick;

#[derive(Default)]
struct Cancel(Arc<AtomicBool>);

impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

type PageResult = Result<Option<(Prepared, Expansion)>, jiji_core::BackendError>;
type PageRead = gpui::Task<PageResult>;

fn read_page(
    page: &Page,
    old: &ChangeDiff,
    index: usize,
    expand: bool,
    keep: &[usize],
    expansion: Expansion,
    stop: &AtomicBool,
) -> PageResult {
    crate::headless::timing("page-start", &old.id, index);
    let result = page.around(index, expand, keep, old, &expansion, stop);
    crate::headless::timing("page-ready", &old.id, index);
    result.map(|result| result.map(|doc| (doc, expansion)))
}

struct Request {
    index: usize,
    expand: bool,
    cancel: Cancel,
}

#[derive(Default)]
pub(super) struct Loading {
    early: Option<(Cancel, PageRead)>,
    page: Option<Page>,
    request: Option<Request>,
    counting: Option<Cancel>,
    counted: bool,
}

impl Loading {
    /// Chain rename matching to the preview so a frame drawing the draft or the
    /// previous selection cannot delay the first paired hunk. The work
    /// belongs to this selection, never to its neighbor or the shared LRU.
    pub(super) fn begin_pairing(&mut self, read: DiffRead, cx: &gpui::App) {
        let cancel = Cancel::default();
        let stop = cancel.0.clone();
        let executor = cx.background_executor().clone();
        let work = cx
            .background_executor()
            .spawn_with_priority(gpui::Priority::High, async move {
                let prepared = match read {
                    DiffRead::Ready(prepared) => prepared,
                    DiffRead::Pending(pending) => {
                        let Ok(prepared) = pending.await else {
                            return Ok(None);
                        };
                        prepared
                    }
                };
                let Some(page) = prepared.page().filter(|p| p.reader.renames_pending()) else {
                    return Ok(None);
                };
                let result = read_page(
                    page,
                    prepared.diff(),
                    0,
                    false,
                    &[],
                    Expansion::new(),
                    &stop,
                );
                if let Ok(Some((paired, _))) = &result {
                    if !stop.load(Ordering::Relaxed) {
                        paired.highlighting(&executor);
                    }
                }
                result
            });
        self.early = Some((cancel, work));
    }

    /// A press can finish matching before release. Install the paired
    /// view immediately in that case. Pending reads, errors and retries
    /// follow the usual page path, without starting another matcher.
    pub(super) fn take_paired(&mut self) -> Option<Prepared> {
        use futures::FutureExt as _;
        let (_, work) = self.early.as_mut()?;
        match (&mut *work).now_or_never()? {
            Ok(Some((paired, _))) if starts_at_first_file(&paired) => {
                self.early = None;
                Some(paired)
            }
            result => {
                *work = gpui::Task::ready(result);
                None
            }
        }
    }

    pub(super) fn install(&mut self, page: Option<Page>) {
        self.page = page;
        if !self.pairing() {
            self.early = None;
        }
    }

    pub(super) fn reader(&self) -> Option<Arc<dyn jiji_core::reader::Reader>> {
        self.page.as_ref().map(|page| page.reader.clone())
    }

    pub(super) fn expanded(&self) -> Option<usize> {
        self.page.as_ref().and_then(|p| p.expanded)
    }

    fn expanding(&self) -> bool {
        self.request.as_ref().is_some_and(|r| r.expand)
    }

    pub(super) fn pending(&self) -> bool {
        self.counting.is_some() || self.request.is_some()
    }

    pub(super) fn pairing(&self) -> bool {
        self.page
            .as_ref()
            .is_some_and(|p| p.reader.renames_pending())
    }
}

// A draft's first deletion can become a rename further down the list.
// Only promote a page to a fresh opening at the top if it has content
// there. Otherwise the ordinary page handoff preserves the path by name.
fn starts_at_first_file(prepared: &Prepared) -> bool {
    prepared
        .diff()
        .files
        .first()
        .is_none_or(|file| !matches!(file.content, FileDiffContent::Omitted))
}

fn expandable(content: &FileDiffContent) -> bool {
    matches!(
        content,
        FileDiffContent::TooLarge { .. }
            | FileDiffContent::Text {
                truncated: true,
                ..
            }
    )
}

impl WorkbenchView {
    pub(super) fn start_loading(&mut self, cx: &mut Context<Self>) {
        if self.diff.loading.page.as_ref().is_some_and(|p| p.preview) {
            self.load_page(self.diff.active_file, false, cx);
        } else {
            self.count_diff(cx);
        }
    }

    /// A click, a file jump and ordinary scrolling all reach the same path.
    pub(super) fn ensure_file(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(page) = &self.diff.loading.page else {
            return;
        };
        if !self.diff.fresh()
            || self
                .diff
                .loading
                .request
                .as_ref()
                .is_some_and(|request| request.index == index)
        {
            return;
        }
        let Some(diff) = self.diff.current() else {
            return;
        };
        let omitted = |i: usize| {
            diff.files
                .get(i)
                .is_some_and(|f| matches!(f.content, FileDiffContent::Omitted))
        };
        let near_edge = self.diff.loading.request.is_none()
            && !page.preview
            && page.expanded.is_none()
            && (omitted(index + 5) || index.checked_sub(5).is_some_and(omitted));
        if omitted(index) || near_edge {
            self.load_page(index, false, cx);
        }
    }

    fn keep_picked_files(&self, diff: &ChangeDiff) -> Vec<usize> {
        let Some(picks) = self.split_picks() else {
            return Vec::new();
        };
        diff.files
            .iter()
            .enumerate()
            .filter_map(|(i, f)| {
                (matches!(picks.get(&f.path), Some(SplitPick::Hunks(_)))
                    && matches!(
                        f.content,
                        FileDiffContent::Text {
                            truncated: false,
                            ..
                        }
                    ))
                .then_some(i)
            })
            .collect()
    }

    fn load_page(&mut self, index: usize, expand: bool, cx: &mut Context<Self>) {
        let Some(page) = self.diff.loading.page.clone() else {
            return;
        };
        let Some((key, old)) = self.diff.loaded.clone() else {
            return;
        };
        if expand {
            crate::headless::timing("expand", &key.id, index);
        }
        let keep = self.keep_picked_files(&old);
        let expansion = self.surface.read(cx).expansion().clone();
        let filling_preview =
            page.preview && !page.reader.renames_pending() && index == 0 && !expand;
        let (request, work) = self
            .diff
            .loading
            .early
            .take()
            .filter(|_| index == 0 && !expand && keep.is_empty() && expansion.is_empty())
            .unwrap_or_else(|| {
                let request = Cancel::default();
                let stop = request.0.clone();
                let priority = if expand
                    || page.reader.renames_pending()
                    || old
                        .files
                        .get(index)
                        .is_some_and(|f| matches!(f.content, FileDiffContent::Omitted))
                {
                    gpui::Priority::High
                } else {
                    gpui::Priority::Medium
                };
                let work = cx
                    .background_executor()
                    .spawn_with_priority(priority, async move {
                        read_page(&page, &old, index, expand, &keep, expansion, &stop)
                    });
                (request, work)
            });
        let request = Request {
            index,
            expand,
            cancel: request,
        };
        let token = request.cancel.0.clone();
        self.diff.loading.request = Some(request);
        cx.spawn(async move |this, cx| {
            let result = work.await;
            // The visible preview may already have syntax colors. Keep
            // it in place until the replacement's first hunks do too.
            if filling_preview && !token.load(Ordering::Relaxed) {
                if let Ok(Some((page, _))) = &result {
                    if let Some(first) = page.highlighting(cx.background_executor()).first() {
                        first.clone().await;
                    }
                }
            }
            let _ = this.update(cx, |this, cx| {
                if token.load(Ordering::Relaxed) || this.diff.want.as_ref() != Some(&key) {
                    return;
                }
                this.diff.loading.request = None;
                let (prepared, expansion) = match result {
                    Ok(Some(read)) => read,
                    Ok(None) => return,
                    Err(err) => {
                        this.diff.error = Some(err.to_string());
                        cx.notify();
                        return;
                    }
                };
                let diff = prepared.diff().clone();
                // A hunk may have been picked or a gap opened while the worker ran.
                if this.surface.read(cx).expansion() != &expansion
                    || this.diff.current().is_some_and(|old| {
                        this.keep_picked_files(old).iter().any(|&i| {
                            !matches!(
                                diff.files[i].content,
                                FileDiffContent::Text {
                                    truncated: false,
                                    ..
                                }
                            )
                        })
                    })
                {
                    this.load_page(index, expand, cx);
                    return;
                }
                let pairing = this.diff.loading.pairing();
                let previous = this.diff.active_file;
                // Keep the reader's position in a stable first file. A
                // provisional header has no such anchor yet, and a deleted
                // path can move to a different row when it becomes a rename.
                let header_only = pairing
                    && this
                        .diff
                        .loading
                        .page
                        .as_ref()
                        .is_some_and(|page| previous >= page.reader.preview_end());
                let path = this
                    .surface
                    .read(cx)
                    .files()
                    .get(previous)
                    .map(|f| f.path.clone());
                let active = path
                    .as_ref()
                    .and_then(|path| {
                        diff.files
                            .iter()
                            .position(|f| f.path == path.as_ref())
                            .or_else(|| {
                                diff.files
                                    .iter()
                                    .position(|f| f.renamed_from.as_deref() == Some(path.as_ref()))
                            })
                    })
                    .unwrap_or_default();
                this.diff.active_file = active;
                this.diff.loading.page = prepared.page().cloned();
                this.diff.error = None;
                this.surface.update(cx, |surface, cx| {
                    surface.install_page(&prepared, cx);
                    if header_only || expand {
                        surface.scroll_to_file(active, cx);
                    }
                });
                this.diff.loaded = Some((key.clone(), diff));
                crate::headless::timing("page-shown", &key.id, index);
                if index == 0 && !expand && expansion.is_empty() && starts_at_first_file(&prepared)
                {
                    this.app
                        .update(cx, |model, _| model.diffs.insert(key, prepared));
                }
                this.select_dropped_files();
                this.rebuild_tree(cx);
                this.sync_resolve_offer(cx);
                this.sync_review(cx);
                this.start_loading(cx);
                if pairing
                    || this.diff.current().is_some_and(|d| {
                        d.files
                            .get(active)
                            .is_some_and(|f| matches!(f.content, FileDiffContent::Omitted))
                    })
                {
                    this.ensure_file(active, cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn count_diff(&mut self, cx: &mut Context<Self>) {
        let Some(visible) = self.diff.current().cloned() else {
            return;
        };
        let load = &mut self.diff.loading;
        if load.counting.is_some() || load.counted {
            return;
        }
        let Some(page) = &load.page else { return };
        let reader = page.reader.clone();
        if reader.moves().is_some()
            || (0..reader.file_count()).all(|i| match reader.known_stat(i) {
                Some(jiji_core::jj::DiffStat::Text { added, removed }) => added.max(removed) < 3,
                Some(_) => true,
                None => false,
            })
        {
            load.counted = true;
            return;
        }
        let work = Cancel::default();
        let stop = work.0.clone();
        load.counting = Some(work);
        cx.spawn(async move |this, cx| {
            // A user holding an arrow key should pay only for the latest change.
            cx.background_executor()
                .timer(Duration::from_millis(55))
                .await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let flag = stop.clone();
            let result = cx
                .background_spawn(async move { reader.index_moves(&visible, &flag) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                this.diff.loading.counting = None;
                this.diff.loading.counted = true;
                if let Err(error) = result {
                    log::warn!("Could not count all diff lines: {error}");
                }
                this.rebuild_tree(cx);
                this.surface.update(cx, |_, cx| cx.notify());
                cx.notify();
            });
        })
        .detach();
    }

    /// Escape dismisses the larger preview before leaving the change.
    /// Dropping the request also invalidates a reply already on the UI queue.
    pub(in crate::views::workbench) fn dismiss_expanded(&mut self, cx: &mut Context<Self>) -> bool {
        let loading = &mut self.diff.loading;
        if loading.expanding() {
            loading.request = None;
            cx.notify();
            return true;
        }
        if loading.request.is_none()
            && loading.expanded() == Some(self.diff.active_file)
            && self.diff.fresh()
        {
            self.load_page(self.diff.active_file, false, cx);
            return true;
        }
        false
    }

    pub(super) fn page_status(
        &self,
        diff: &ChangeDiff,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let page = self.diff.loading.page.as_ref()?;
        let at = self.diff.active_file;
        let file = diff.files.get(at)?;
        // A Git object header can tell us it cannot fit even an expanded
        // read. Don't offer a retry that is guaranteed to fail.
        let beyond_limit = page.expanded == Some(at)
            || (matches!(file.content, FileDiffContent::TooLarge { .. })
                && matches!(
                    page.reader.known_stat(at),
                    Some(jiji_core::jj::DiffStat::Unavailable)
                ));
        let expand = expandable(&file.content) && !beyond_limit && !file.has_conflict;
        let offer = expand && self.diff.fresh() && self.diff.loading.request.is_none();
        let expanding = self.diff.loading.expanding();
        let expanded =
            page.expanded == Some(at) && self.diff.loading.request.is_none() && self.diff.fresh();
        // Filling in neighboring files should not briefly take a row
        // away from a diff the reader can already see.
        let loading_file = self.diff.loading.request.is_some()
            && (matches!(file.content, FileDiffContent::Omitted)
                || page.expanded == Some(at)
                || expand);
        let search = self
            .diff
            .find_open
            .then(|| self.surface.read(cx).search_status())
            .flatten();
        let text = if page.reader.renames_pending() {
            "Matching renamed files…"
        } else if expanding {
            "Loading a larger preview…"
        } else if loading_file {
            "Loading file changes…"
        } else if offer {
            "Open a larger, read-only preview."
        } else if beyond_limit && expandable(&file.content) {
            "This file exceeds the expanded preview limit (16 MiB or 100,000 lines)."
        } else if let Some(search) = search {
            search
        } else if expanded {
            "Large file preview · Read only"
        } else {
            return None;
        };
        let t = theme(cx);
        Some(
            h_flex()
                .id("page-status")
                .status(text)
                .flex_shrink_0()
                .px(px(12.))
                .py(px(4.))
                .gap(px(8.))
                .border_t_1()
                .border_color(t.border2)
                .text_size(px(TEXT_S))
                .text_color(t.text2)
                .child(text)
                .when(expanding || expanded, |row| {
                    row.child(
                        btn(
                            "dismiss-preview",
                            if expanding { "Cancel" } else { "Close preview" },
                        )
                        .small()
                        .tooltip(if expanding {
                            "Stop loading this preview (Esc)"
                        } else {
                            "Return to the standard preview (Esc)"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.dismiss_expanded(cx);
                        })),
                    )
                })
                .when(offer, |row| {
                    row.child(
                        btn("expand-file", "Load this file")
                            .small()
                            .tooltip("Read up to 16 MiB and 100,000 lines for this file")
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.load_page(at, true, cx)),
                            ),
                    )
                })
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;

    #[test]
    fn an_early_match_below_the_top_keeps_the_page_handoff() {
        let (_temp, draft) = crate::diff::page::tests::rename_preview();
        let pair = read_page(
            draft.page().unwrap(),
            draft.diff(),
            93,
            false,
            &[],
            Expansion::new(),
            &AtomicBool::new(false),
        );
        let mut loading = Loading {
            early: Some((Cancel::default(), gpui::Task::ready(pair))),
            ..Loading::default()
        };
        assert!(loading.take_paired().is_none());
        let (_cancel, work) = loading.early.take().unwrap();
        let (paired, _) = work.now_or_never().unwrap().unwrap().unwrap();
        assert!(matches!(
            paired.diff().files[0].content,
            FileDiffContent::Omitted
        ));
        assert!(matches!(
            paired.diff().files[93].content,
            FileDiffContent::Text { .. }
        ));
    }

    #[gpui::test]
    fn filling_in_other_files_does_not_resize_the_visible_diff(cx: &mut gpui::TestAppContext) {
        use crate::testing::{install, jj_repo, scratch};
        use jiji_core::RepoBackend as _;
        use std::path::Path;

        let dir = scratch("page-status");
        let path = jj_repo(&dir, "repo");
        let root = Path::new(&path);
        for i in 0..12 {
            std::fs::write(root.join(format!("{i}.txt")), "hello\n").unwrap();
        }
        let snapshot = jiji_core::JjBackend::default().refresh(root).unwrap();
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.plant_repo(snapshot, cx));
        let window = cx.add_window(crate::shell::Shell::new);
        cx.run_until_parked();
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        view.update(cx, |v, cx| {
            // Revisit the cached first hunk before the rest of its page is ready.
            let key = v.diff.want.clone().unwrap();
            let first = Page::first(v.diff.loading.reader().unwrap()).unwrap();
            v.show_diff(key, first, cx);
            assert!(v.diff.loading.request.is_some());
            let diff = v.diff.current().unwrap().clone();
            assert!(v.page_status(&diff, cx).is_none());
            // A jump to an unloaded file still needs progress feedback.
            v.diff.active_file = 11;
            v.ensure_file(11, cx);
            assert!(v.page_status(&diff, cx).is_some());
        });
    }

    #[gpui::test]
    fn cancelling_and_closing_a_large_preview_leave_the_selected_change_in_place(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::shell::Shell;
        use crate::testing::{install, jj_repo, press, scratch};
        use jiji_core::RepoBackend as _;
        use std::path::Path;

        let dir = scratch("cancel-preview");
        let path = jj_repo(&dir, "large");
        let root = Path::new(&path);
        std::fs::write(root.join("long.txt"), "a line\n".repeat(20_001)).unwrap();
        let snapshot = jiji_core::JjBackend::default().refresh(root).unwrap();
        let wc = snapshot.working_copy.clone();
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        let check = |cx: &mut gpui::TestAppContext, expanded: bool| {
            view.read_with(cx, |v, cx| {
                assert_eq!(v.visible_path(&path, &wc, cx).as_deref(), Some("long.txt"));
                assert_eq!(v.diff.expanded_file(), expanded.then_some(0));
                let file = &v.diff.current().unwrap().files[0];
                let FileDiffContent::Text { truncated, .. } = &file.content else {
                    panic!("expected text");
                };
                assert_ne!(*truncated, expanded);
            });
        };
        check(cx, false);
        view.update(cx, |v, cx| {
            assert!(!v.dismiss_expanded(cx));
            v.load_page(0, true, cx);
            let token = v.diff.loading.request.as_ref().unwrap().cancel.0.clone();
            assert!(!token.load(Ordering::Relaxed));
            assert!(v.dismiss_expanded(cx));
            assert!(token.load(Ordering::Relaxed));
            assert!(!v.diff.loading.expanding());
        });
        cx.run_until_parked();
        check(cx, false);
        view.update(cx, |v, cx| v.load_page(0, true, cx));
        cx.run_until_parked();
        check(cx, true);
        press(window.into(), "escape", cx);
        check(cx, false);
    }

    #[gpui::test]
    fn a_selection_can_stop_early_pairing_without_cancelling_the_shared_preview(
        cx: &mut gpui::TestAppContext,
    ) {
        let (_temp, draft) = crate::diff::page::tests::rename_preview();
        let pending = cx.executor().spawn(async move { Ok(draft) }).shared();
        let mut loading = Loading::default();
        cx.update(|cx| loading.begin_pairing(DiffRead::Pending(pending.clone()), cx));
        let cancelled = loading.early.as_ref().unwrap().0 .0.clone();
        assert!(!cancelled.load(Ordering::Relaxed));
        // Leave while both the draft and its continuation are queued.
        drop(loading);
        assert!(cancelled.load(Ordering::Relaxed));

        // Return to the same selection. The worker can finish before
        // the UI installs its draft, even after dropping the first job.
        let mut loading = Loading::default();
        cx.update(|cx| loading.begin_pairing(DiffRead::Pending(pending.clone()), cx));
        cx.run_until_parked();
        let draft = pending.peek().unwrap().as_ref().unwrap();
        loading.install(draft.page().cloned());
        assert!(loading.pairing());
        let (_cancel, task) = loading.early.take().unwrap();
        let (paired, _) = task.now_or_never().unwrap().unwrap().unwrap();
        assert_eq!(paired.diff().files.len(), 110);
        assert_eq!(
            paired.diff().files[0].renamed_from.as_deref(),
            Some("a/000")
        );
        assert_eq!(draft.diff().files.len(), 220);

        // A later press can arrive with the provisional document cached.
        let mut cached = Loading::default();
        cx.update(|cx| cached.begin_pairing(DiffRead::Ready(draft.clone()), cx));
        cx.run_until_parked();
        let paired = cached.take_paired().unwrap();
        assert_eq!(paired.diff().files.len(), 110);
        assert!(cached.early.is_none());

        let mut waiting = Loading::default();
        cx.update(|cx| waiting.begin_pairing(DiffRead::Ready(draft.clone()), cx));
        assert!(waiting.take_paired().is_none());
        assert!(waiting.early.is_some());
        cx.run_until_parked();
        assert_eq!(waiting.take_paired().unwrap().diff().files.len(), 110);
        assert!(waiting.take_paired().is_none());
    }
}
