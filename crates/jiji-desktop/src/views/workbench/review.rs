//! Local, per-change review. The ledger is opened on demand and all
//! fingerprinting and persistence stay off the UI thread.
use std::sync::atomic::{AtomicBool, Ordering};

use crate::app::DiffKey;
use crate::logic::split::{HunkPick, Selection, SplitPick};
use crate::theme::{theme, TEXT_S};
use crate::ui::{
    btn, h_flex, icon_btn, scrollbar, truncated, vertical_only, wrapped, IconName, InputEvent,
    NodeExt as _, ScrollY as _,
};
use gpui::{AnyElement, Role, UniformListScrollHandle};
use jiji_core::review::{
    Action, Actor, Anchor, Document, Edit, NoteState, ReviewStore, Status, HUMAN,
};

use super::*;

fn note_target(path: &str, anchor: Option<&Anchor>) -> String {
    match anchor {
        Some(Anchor {
            line: Some((side, n)),
            ..
        }) => {
            let name = match side {
                jiji_core::review::Side::Old => "Old",
                jiji_core::review::Side::New => "New",
            };
            format!("{name} line {n} · {path}")
        }
        Some(anchor) => format!("Hunk {} · {path}", anchor.hunk),
        None => path.to_owned(),
    }
}

struct Read(Arc<AtomicBool>);
impl Drop for Read {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Panel {
    #[default]
    Closed,
    Notes,
    Changes,
}

/// Computed once per ledger version on the worker that reconciled it.
/// Drawing the bar shouldn't walk all files and hunks on every frame.
#[derive(Default)]
struct Coverage {
    reviewed: usize,
    partial: bool,
    changed: Vec<usize>,
    note_files: Vec<Option<usize>>,
}

impl Coverage {
    fn compute(status: Status) -> (Status, Self) {
        let mut coverage = Self::default();
        for (i, file) in status.files.iter().enumerate() {
            if file.reviewed_by(HUMAN) {
                coverage.reviewed += 1;
            } else if !coverage.partial {
                coverage.partial = file
                    .hunks
                    .iter()
                    .any(|h| h.owners.iter().any(|s| s == HUMAN));
            }
            if file.outdated.iter().any(|s| s == HUMAN) {
                coverage.changed.push(i);
            }
        }
        if !status.notes.is_empty() {
            let paths: std::collections::HashMap<_, _> = status
                .files
                .iter()
                .enumerate()
                .map(|(i, f)| (f.path.as_str(), i))
                .collect();
            coverage.note_files = status
                .notes
                .iter()
                .map(|n| paths.get(n.path.as_str()).copied())
                .collect();
        }
        (status, coverage)
    }

    fn changes(&self, status: &Status) -> usize {
        self.changed.len() + status.missing_paths.len()
    }
}

fn first_pending(file: &jiji_core::review::File) -> Option<Anchor> {
    file.hunks
        .iter()
        .find(|h| !h.owners.iter().any(|s| s == HUMAN))
        .map(|h| Anchor {
            hunk: h.number,
            line: None,
        })
}

struct Draft {
    path: String,
    anchor: Option<Anchor>,
    identity: String,
    stale: bool,
}

pub(super) struct Review {
    pub(super) open: bool,
    pub(super) only_pending: bool,
    key: Option<DiffKey>,
    doc: Option<Arc<Document>>,
    status: Option<Rc<Status>>,
    read: Option<Read>,
    saving: bool,
    error: Option<String>,
    panel: Panel,
    coverage: Coverage,
    changes: UniformListScrollHandle,
    note: Entity<TextInput>,
    compose: Option<Draft>,
    focused_note: Option<u64>,
}

impl Review {
    pub(super) fn new(window: &mut Window, cx: &mut Context<WorkbenchView>) -> Self {
        let note = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Local note")
                .placeholder("Write a local note…")
        });
        cx.subscribe_in(&note, window, |this, _, event, window, cx| {
            match event {
                InputEvent::Submit => this.save_note(window, cx),
                InputEvent::Cancel => this.cancel_note(window, cx),
                _ => {}
            }
            cx.notify();
        })
        .detach();
        Self {
            open: false,
            only_pending: false,
            key: None,
            doc: None,
            status: None,
            read: None,
            saving: false,
            error: None,
            panel: Panel::Closed,
            coverage: Coverage::default(),
            changes: UniformListScrollHandle::default(),
            note,
            compose: None,
            focused_note: None,
        }
    }

    fn install(&mut self, (status, coverage): (Status, Coverage)) {
        if self.panel == Panel::Changes && coverage.changes(&status) == 0 {
            self.panel = Panel::Closed;
        }
        self.status = Some(Rc::new(status));
        self.coverage = coverage;
    }

    fn toggle_panel(&mut self, panel: Panel) {
        self.focused_note = None;
        self.panel = if self.panel == panel {
            Panel::Closed
        } else {
            panel
        };
    }

    fn reset(&mut self) {
        self.compose = None;
        self.clear_ledger();
    }

    fn clear_ledger(&mut self) {
        self.key = None;
        self.read = None;
        self.saving = false;
        self.error = None;
        self.doc = None;
        self.status = None;
        self.coverage = Coverage::default();
        self.changes = UniformListScrollHandle::default();
        self.focused_note = None;
    }
}

impl WorkbenchView {
    pub(super) fn review_status(&self) -> Option<Rc<Status>> {
        if !self.review.open
            || !self.diff.fresh()
            || self.diff.loaded.as_ref().map(|(key, _)| key) != self.review.key.as_ref()
        {
            return None;
        }
        self.review.status.clone()
    }

    pub(super) fn open_change_review(
        &mut self,
        path: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.header.tray != header::Tray::None {
            self.close_tray(window, cx);
        }
        self.review.open = true;
        self.review.only_pending = false;
        if !self.review.saving && self.review.compose.is_none() {
            self.review.reset();
            self.review.panel = Panel::Closed;
        }
        if let Some(path) = path {
            self.take_diff_intent(crate::app::UiIntent::File(path), window, cx);
        } else {
            self.show_editable_diff(cx);
        }
        self.sync_review(cx);
        self.rebuild_tree(cx);
        cx.notify();
    }

    pub(super) fn toggle_review(&mut self, cx: &mut Context<Self>) {
        if self.header.tray != header::Tray::None
            || (!self.review.open && self.diff.review_reader().is_none())
        {
            return;
        }
        self.review.open = !self.review.open;
        self.review.only_pending = false;
        self.review.panel = Panel::Closed;
        self.review.reset();
        self.sync_review(cx);
        self.rebuild_tree(cx);
        cx.notify();
    }

    pub(super) fn dismiss_review(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if !self.review.open || self.diff.review_reader().is_none() {
            return false;
        }
        if self.review.compose.is_some() {
            self.cancel_note(window, cx);
        } else if self.review.panel != Panel::Closed {
            self.review.panel = Panel::Closed;
            cx.notify();
        } else {
            self.toggle_review(cx);
        }
        true
    }

    pub(super) fn sync_review(&mut self, cx: &mut Context<Self>) {
        self.load_review(false, cx);
    }

    fn refreshing_review(&self) -> bool {
        self.review
            .key
            .as_ref()
            .is_some_and(|old| self.diff.refreshing(old))
    }

    fn load_review(&mut self, force: bool, cx: &mut Context<Self>) {
        if !self.review.open {
            return;
        }
        let same = self.refreshing_review();
        let Some((key, reader)) = self.diff.review_reader() else {
            if !same {
                self.review.reset();
            }
            return;
        };
        if same {
            if self.review.saving || (!force && self.review.key.as_ref() == Some(&key)) {
                return;
            }
            // Keep focus and the draft through rename pairing and watcher refreshes.
            self.review.clear_ledger();
        } else {
            self.review.reset();
        }
        self.review.key = Some(key);
        let stop = Arc::new(AtomicBool::new(false));
        self.review.read = Some(Read(stop.clone()));
        let store = ReviewStore::new(self.app.read(cx).review_dir(&self.snapshot.repo_path));
        let flag = stop.clone();
        let job = cx.background_spawn(async move {
            reader
                .review_document(&flag)?
                .map(|doc| {
                    store
                        .status(&doc)
                        .map(Coverage::compute)
                        .map(|status| (doc, status))
                })
                .transpose()
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                this.review.read = None;
                match result {
                    Ok(Some((doc, status))) => {
                        if let Some(draft) = &mut this.review.compose {
                            draft.stale = doc.file_identity(&draft.path) != Some(&draft.identity);
                        }
                        this.review.doc = Some(Arc::new(doc));
                        this.review.install(status);
                    }
                    Ok(None) => return,
                    Err(error) => this.review.error = Some(error.to_string()),
                }
                this.rebuild_tree(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn save_review(&mut self, action: Action, cx: &mut Context<Self>) {
        let (Some(status), Some(doc), Some(key)) = (
            self.review_status(),
            self.review.doc.clone(),
            self.review.key.clone(),
        ) else {
            return;
        };
        if self.review.saving {
            return;
        }
        let submitted = matches!(action, Action::Note { .. })
            .then(|| self.review.note.read(cx).text().to_owned());
        let model = self.app.read(cx);
        let store = ReviewStore::new(model.review_dir(&self.snapshot.repo_path));
        let host = model.host.clone();
        self.review.saving = true;
        self.review.error = None;
        let edit = Edit {
            commit_id: status.commit_id.clone(),
            version: status.version,
            actor: Actor::Human,
            action,
        };
        let pinned = doc.clone();
        let job = cx.background_spawn(async move {
            store
                .edit(host.backend_for(&key.repo), &key.id, &pinned, edit)
                .map(Coverage::compute)
        });
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                if !this
                    .review
                    .doc
                    .as_ref()
                    .is_some_and(|now| Arc::ptr_eq(&doc, now))
                {
                    return;
                }
                this.review.saving = false;
                match result {
                    Ok(status) => {
                        let saved = submitted.as_deref() == Some(this.review.note.read(cx).text());
                        if saved {
                            this.review.focused_note = status.0.notes.last().map(|n| n.id);
                        }
                        this.review.install(status);
                        if saved {
                            this.review.compose = None;
                            this.review.panel = Panel::Notes;
                        }
                        this.rebuild_tree(cx);
                    }
                    Err(err) => this.review.error = Some(err.to_string()),
                }
                // A watcher may have requested a newer version during the save.
                this.sync_review(cx);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    pub(super) fn review_part(
        &mut self,
        file: usize,
        hunk: Option<usize>,
        note: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(status) = self.review_status() else {
            return;
        };
        let Some(f) = status.files.get(file) else {
            return;
        };
        if self.review.saving {
            return;
        }
        if note {
            self.compose_note(
                f.path.clone(),
                hunk.map(|hunk| Anchor { hunk, line: None }),
                window,
                cx,
            );
        } else {
            let checked = match hunk {
                None => f.reviewed_by(HUMAN),
                Some(n) => f
                    .hunks
                    .iter()
                    .find(|h| h.number == n)
                    .is_some_and(|h| h.owners.iter().any(|owner| owner == HUMAN)),
            };
            self.save_review(
                Action::Mark {
                    path: f.path.clone(),
                    hunk,
                    reviewed: !checked,
                },
                cx,
            );
        }
    }

    fn compose_note(
        &mut self,
        path: String,
        anchor: Option<Anchor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.review.saving {
            return;
        }
        // Keep the existing draft attached to its original location.
        if self
            .review
            .compose
            .as_ref()
            .is_some_and(|draft| !draft.stale)
            && !self.review.note.read(cx).is_empty()
        {
            self.review.error =
                Some("Save or cancel your current note before starting another.".into());
        } else {
            self.review.error = None;
            self.review.panel = Panel::Closed;
            let Some(identity) = self
                .review
                .doc
                .as_ref()
                .and_then(|doc| doc.file_identity(&path))
            else {
                return;
            };
            if self.review.compose.is_none() {
                self.review
                    .note
                    .update(cx, |input, cx| input.set_text("", cx));
            }
            self.review.compose = Some(Draft {
                path,
                anchor,
                identity: identity.to_owned(),
                stale: false,
            });
        }
        self.review
            .note
            .update(cx, |input, cx| input.focus(window, cx));
        cx.notify();
    }

    pub(super) fn compose_line(
        &mut self,
        commit: &str,
        path: &str,
        anchor: Anchor,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(status) = self.review_status() else {
            return;
        };
        let Some((side, n)) = anchor.line else { return };
        let current =
            status
                .files
                .iter()
                .find(|file| file.path == path)
                .and_then(|file| match side {
                    jiji_core::review::Side::Old => file.line_anchor(Some(n), None),
                    jiji_core::review::Side::New => file.line_anchor(None, Some(n)),
                });
        if status.commit_id != commit
            || current.as_ref() != Some(&anchor)
            || self.split_picks().is_some()
        {
            self.review.error = Some("This line changed. Choose it again to leave a note.".into());
            cx.notify();
            return;
        }
        self.compose_note(path.to_owned(), Some(anchor), window, cx);
    }

    pub(super) fn note_here(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(status) = self.review_status() else {
            return;
        };
        match self.surface.read(cx).review_line() {
            Some((path, anchor)) => self.compose_line(&status.commit_id, &path, anchor, window, cx),
            None => {
                self.review.error =
                    Some("Select a line inside a changed hunk to leave a note.".into());
                cx.notify();
            }
        }
    }

    pub(super) fn show_note(&mut self, id: u64, cx: &mut Context<Self>) {
        if self
            .review_status()
            .is_some_and(|status| status.notes.iter().any(|n| n.id == id))
        {
            self.review.focused_note = Some(id);
            self.review.panel = Panel::Notes;
            cx.notify();
        }
    }

    fn cancel_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.review.compose = None;
        self.review.error = None;
        window.focus(&self.surface.focus_handle(cx), cx);
        cx.notify();
    }

    fn save_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(draft) = &self.review.compose else {
            return;
        };
        if draft.stale || self.review_status().is_none() || self.review.saving {
            return;
        }
        let (path, anchor) = (draft.path.clone(), draft.anchor.clone());
        let body = self.review.note.read(cx).text().trim().to_owned();
        if body.is_empty() {
            return;
        }
        self.save_review(Action::Note { path, anchor, body }, cx);
        window.focus(&self.surface.focus_handle(cx), cx);
    }

    fn review_jump(&mut self, file: usize, anchor: Option<Anchor>, cx: &mut Context<Self>) {
        self.jump_to_file(file, cx);
        if let Some(anchor) = anchor {
            self.surface
                .update(cx, |s, cx| s.scroll_to_anchor(file, anchor, cx));
        }
    }

    pub(super) fn next_pending(&mut self, cx: &mut Context<Self>) {
        let Some(status) = self.review_status() else {
            return;
        };
        let len = status.files.len();
        for step in 1..=len {
            let i = (self.diff.active_file + step) % len;
            let f = &status.files[i];
            if !f.reviewed_by(HUMAN) {
                self.review_jump(i, first_pending(f), cx);
                break;
            }
        }
    }

    pub(super) fn review_split(
        &mut self,
        reviewed: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(status) = self.review_status() else {
            return;
        };
        let mut picks = Selection::new();
        for f in &status.files {
            if f.reviewed_by(HUMAN) || f.hunks.is_empty() {
                if f.reviewed_by(HUMAN) == reviewed {
                    picks.insert(f.path.clone(), SplitPick::All);
                }
            } else {
                let hunks: std::collections::BTreeMap<_, _> = f
                    .hunks
                    .iter()
                    .enumerate()
                    .filter(|(_, h)| h.owners.iter().any(|s| s == HUMAN) == reviewed)
                    .map(|(i, _)| (i, HunkPick::All))
                    .collect();
                if !hunks.is_empty() {
                    let pick = if hunks.len() == f.hunks.len() {
                        SplitPick::All
                    } else {
                        SplitPick::Hunks(hunks)
                    };
                    picks.insert(f.path.clone(), pick);
                }
            }
        }
        self.review.only_pending = false;
        self.rebuild_tree(cx);
        if let Some(doc) = self.review.doc.clone() {
            self.open_review_split(picks, status, doc, window, cx);
        }
    }

    fn changes_list(&self, count: usize, cx: &mut Context<Self>) -> AnyElement {
        const HEIGHT: f32 = 29.;
        let scroll = &self.review.changes;
        let rows = vertical_only(gpui::uniform_list(
            "changed-marks",
            count,
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                let Some(status) = this.review_status() else {
                    return vec![];
                };
                let changed = &this.review.coverage.changed;
                range
                    .filter_map(|i| {
                        let file = changed.get(i).copied();
                        let label = if let Some(index) = file {
                            let f = status.files.get(index)?;
                            let reason = if f.reviewed_by(HUMAN) {
                                "Reviewed hunk removed"
                            } else {
                                "Changed"
                            };
                            format!("{reason} · {}", f.path)
                        } else {
                            format!("Missing · {}", status.missing_paths.get(i - changed.len())?)
                        };
                        let row = h_flex()
                            .id(("changed-path", i))
                            .aria_label(label.clone())
                            .tooltip(crate::ui::tooltip(label.clone()))
                            .w_full()
                            .h(px(HEIGHT))
                            .gap(px(6.))
                            .pr(px(8.))
                            .child(div().flex_1().min_w_0().child(truncated(label)));
                        Some(row.when_some(file, |row, index| {
                            let anchor = first_pending(&status.files[index]);
                            row.child(
                                btn(("changed-show", index), "Show")
                                    .small()
                                    .ghost()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.review_jump(index, anchor.clone(), cx);
                                    })),
                            )
                        }))
                    })
                    .collect()
            }),
        ))
        .size_full()
        .track_scroll(scroll);
        div()
            .id("review-changes-list")
            .debug_selector(|| "review-changes-list".into())
            .relative()
            .w_full()
            .h(px(count.min(5) as f32 * HEIGHT))
            .child(rows)
            .child(scrollbar(
                "review-changes-scroll",
                &scroll.0.borrow().base_handle,
            ))
            .into_any_element()
    }

    pub(super) fn render_review(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.review.open
            || (self.diff.review_reader().is_none()
                && !(self.review.compose.is_some() && self.refreshing_review()))
            || self.header.tray != header::Tray::None
        {
            return None;
        }
        let t = theme(cx);
        let status = self.review_status();
        let busy = self.review.read.is_some() || self.review.saving || !self.diff.fresh();
        let mut bar = h_flex().flex_wrap().gap(px(6.)).w_full();
        if let Some(status) = &status {
            let count = self.review.coverage.reviewed;
            let changed = self.review.coverage.changes(status);
            let total = status.files.len();
            let pending = total > count;
            let split = pending
                && (count > 0 || self.review.coverage.partial)
                && !busy
                && self
                    .header_node()
                    .is_some_and(|n| n.kind != jiji_core::snapshot::NodeKind::Immutable);
            bar = bar
                .child(
                    div()
                        .id("review-progress")
                        .status(format!("{count} of {total} files reviewed"))
                        .text_color(t.text1)
                        .child(format!("{count}/{total} reviewed")),
                )
                .child(
                    btn("review-next", "Next")
                        .small()
                        .disabled(!pending)
                        .tooltip(format!(
                            "Next unreviewed file ({})",
                            crate::shortcuts::display(cx, "⌘⇧U")
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.next_pending(cx))),
                )
                .child(
                    btn("review-filter", "Unreviewed")
                        .small()
                        .selected(self.review.only_pending)
                        .tooltip("Show only unreviewed files in the tree")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.review.only_pending = !this.review.only_pending;
                            this.rebuild_tree(cx);
                            if this.review.only_pending {
                                this.reveal_pending_tree(cx);
                            }
                            cx.notify();
                        })),
                )
                .child(
                    btn("review-notes", format!("Notes {}", status.notes.len()))
                        .small()
                        .selected(self.review.panel == Panel::Notes)
                        .tooltip(format!(
                            "Show all notes. Right-click a line to add a note ({})",
                            crate::shortcuts::display(cx, "⌘⇧L")
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.review.toggle_panel(Panel::Notes);
                            cx.notify();
                        })),
                )
                .when(changed > 0, |bar| {
                    bar.child(
                        btn("review-changes", format!("Changed {changed}"))
                            .small()
                            .selected(self.review.panel == Panel::Changes)
                            .tooltip("Your changed marks and previously marked files missing from this change")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.review.toggle_panel(Panel::Changes);
                                cx.notify();
                            })),
                    )
                })
                .when(split, |bar| {
                    bar.child(
                        btn("review-split", "Split reviewed…")
                            .small()
                            .tooltip("Review the selection before splitting")
                            .on_click(cx.listener(|this, _, w, cx| this.review_split(true, w, cx))),
                    )
                    .child(
                        btn("review-rest", "Split rest…")
                            .small()
                            .tooltip("Split the unreviewed edits")
                            .on_click(
                                cx.listener(|this, _, w, cx| this.review_split(false, w, cx)),
                            ),
                    )
                });
        }
        if busy {
            bar = bar.child(if self.review.saving {
                "Saving…"
            } else {
                "Reading local review…"
            });
        }
        bar = bar
            .child(div().flex_1())
            .child(
                icon_btn("review-refresh", IconName::Refresh)
                    .size(22., 13.)
                    .disabled(busy)
                    .tooltip("Reload local marks and notes")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.load_review(true, cx);
                    })),
            )
            .child(
                icon_btn("review-close", IconName::Close)
                    .size(22., 13.)
                    .tooltip("Close local review (esc)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_review(cx))),
            );
        let mut panel = v_flex()
            .id("local-review")
            .role(Role::Group)
            .aria_label("Local review")
            .debug_selector(|| "local-review".into())
            .flex_shrink_0()
            .w_full()
            .px(px(10.))
            .py(px(5.))
            .gap(px(6.))
            .border_b_1()
            .border_color(t.border2)
            .text_size(px(TEXT_S))
            .text_color(t.text2)
            .child(bar);
        if let Some(err) = &self.review.error {
            panel = panel.child(
                div()
                    .id("review-error")
                    .alert(err.clone())
                    .text_color(t.danger)
                    .child(wrapped(err.clone())),
            );
        }
        if let Some(draft) = &self.review.compose {
            if draft.stale {
                let message =
                    "This file changed. Choose Note on a file, hunk or line to move your draft.";
                panel = panel.child(
                    div()
                        .id("review-draft-stale")
                        .status(message)
                        .child(wrapped(message)),
                );
            }
            let target = note_target(&draft.path, draft.anchor.as_ref());
            panel = panel.child(
                h_flex()
                    .gap(px(6.))
                    .child(div().max_w(px(160.)).child(truncated(target)))
                    .child(div().min_w_0().flex_1().child(self.review.note.clone()))
                    .child(
                        btn("review-save", "Save")
                            .small()
                            .disabled(
                                busy || status.is_none()
                                    || draft.stale
                                    || self.review.note.read(cx).is_empty(),
                            )
                            .on_click(cx.listener(|this, _, w, cx| this.save_note(w, cx))),
                    )
                    .child(
                        btn("review-cancel", "Cancel")
                            .small()
                            .ghost()
                            .on_click(cx.listener(|this, _, w, cx| this.cancel_note(w, cx))),
                    ),
            );
        }
        if self.review.panel == Panel::Changes {
            if let Some(status) = &status {
                panel = panel.child(self.changes_list(self.review.coverage.changes(status), cx));
            }
        }
        if self.review.panel == Panel::Notes {
            if let Some(status) = status {
                let mut list = div()
                    .id((
                        "review-notes-list",
                        self.review.focused_note.unwrap_or(0) as usize,
                    ))
                    .max_h(px(160.))
                    .scroll_y()
                    .when(status.notes.is_empty(), |l| {
                        l.child("Right-click a line, or use Note beside a file or hunk.")
                    });
                let first = self.review.focused_note;
                let notes = status
                    .notes
                    .iter()
                    .enumerate()
                    .filter(|(_, n)| Some(n.id) == first)
                    .chain(
                        status
                            .notes
                            .iter()
                            .enumerate()
                            .filter(|(_, n)| Some(n.id) != first),
                    );
                for (index, n) in notes {
                    let id = n.id;
                    let file = self.review.coverage.note_files[index];
                    let anchor = n.anchor.clone();
                    let state = match n.state {
                        NoteState::Moved => " · moved",
                        NoteState::Stale => " · stale",
                        NoteState::Current => "",
                    };
                    let label = format!(
                        "{} · {}{state}",
                        note_target(&n.path, anchor.as_ref()),
                        n.author
                    );
                    let resolved = n.resolved;
                    let can_jump = file.is_some() && n.state != NoteState::Stale;
                    list = list.child(
                        h_flex()
                            .w_full()
                            .gap(px(6.))
                            .py(px(3.))
                            .child(
                                v_flex()
                                    .min_w_0()
                                    .flex_1()
                                    .child(div().text_color(t.text3).child(truncated(label)))
                                    .child(
                                        div()
                                            .text_color(if resolved { t.text3 } else { t.text1 })
                                            .child(wrapped(n.body.clone())),
                                    ),
                            )
                            .when(can_jump, |row| {
                                row.child(
                                    btn(("note-goto", id as usize), "Show")
                                        .small()
                                        .ghost()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.review_jump(file.unwrap(), anchor.clone(), cx)
                                        })),
                                )
                            })
                            .child(
                                btn(
                                    ("note-resolve", id as usize),
                                    if resolved { "Reopen" } else { "Resolve" },
                                )
                                .small()
                                .disabled(busy)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.save_review(
                                            Action::Resolve {
                                                id,
                                                resolved: !resolved,
                                            },
                                            cx,
                                        )
                                    },
                                )),
                            ),
                    );
                }
                panel = panel.child(list);
            }
        }
        Some(panel.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{install, jj_repo, press, scratch};
    use jiji_core::RepoBackend as _;
    use std::{fs, path::Path};

    #[gpui::test]
    fn a_note_survives_refresh_and_requires_a_new_target_if_its_file_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = scratch("review-draft");
        let repo = jj_repo(&dir, "review");
        let root = Path::new(&repo);
        let backend = jiji_core::JjBackend::default();
        let story = root.join("story");
        fs::write(&story, "one\n").unwrap();
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.plant_repo(backend.refresh(root).unwrap(), cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        press(window.into(), "cmd-shift-r", cx);
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        let choose = |cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |_, w, cx| {
                    view.update(cx, |v, cx| {
                        v.review_part(0, Some(1), true, w, cx);
                    })
                })
                .unwrap();
            cx.run_until_parked();
        };
        let refresh = |cx: &mut gpui::TestAppContext| {
            model.update(cx, |m, cx| {
                m.apply_snapshot(Arc::new(backend.refresh(root).unwrap()), cx)
            });
            cx.run_until_parked();
            view.read_with(cx, |v, _| assert!(v.review.compose.is_some()));
        };
        let save = |cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |_, w, cx| view.update(cx, |v, cx| v.save_note(w, cx)))
                .unwrap();
            cx.run_until_parked();
        };
        choose(cx);
        cx.simulate_input(window.into(), "Review ");
        fs::write(root.join("unrelated"), "separate\n").unwrap();
        refresh(cx);
        cx.simulate_input(window.into(), "this");
        view.read_with(cx, |v, cx| {
            assert_eq!(v.review.note.read(cx).text(), "Review this")
        });
        fs::write(&story, "different\n").unwrap();
        refresh(cx);
        save(cx);
        view.read_with(cx, |v, cx| {
            assert!(v.review_status().unwrap().notes.is_empty());
            assert_eq!(v.review.note.read(cx).text(), "Review this");
        });
        choose(cx);
        save(cx);
        view.read_with(cx, |v, _| {
            let status = v.review_status().unwrap();
            assert_eq!(status.notes[0].body, "Review this");
            assert_eq!(status.notes[0].path, "story");
            assert!(v.review.compose.is_none());
        });
    }

    #[gpui::test]
    fn lost_marks_stay_visible_when_no_current_edit_needs_review(cx: &mut gpui::TestAppContext) {
        let dir = scratch("missing-review");
        let repo = jj_repo(&dir, "review");
        let root = Path::new(&repo);
        let backend = jiji_core::JjBackend::default();
        let story = root.join("story");
        let extra = root.join("extra");
        let base = (1..=36).map(|i| format!("line {i}\n")).collect::<String>();
        fs::write(&story, &base).unwrap();
        let id = backend.refresh(root).unwrap().working_copy;
        backend.new_change(root, &id).unwrap();
        let first = base.replace("line 5\n", "edited\n");
        fs::write(&story, first.replace("line 30\n", "later\n")).unwrap();
        fs::write(&extra, "temporary\n").unwrap();
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.plant_repo(backend.refresh(root).unwrap(), cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        press(window.into(), "cmd-shift-r", cx);
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        for path in ["story", "extra"] {
            view.update(cx, |v, cx| {
                v.save_review(
                    Action::Mark {
                        path: path.into(),
                        hunk: None,
                        reviewed: true,
                    },
                    cx,
                )
            });
            cx.run_until_parked();
        }
        let refresh = |cx: &mut gpui::TestAppContext| {
            model.update(cx, |m, cx| {
                m.apply_snapshot(Arc::new(backend.refresh(root).unwrap()), cx)
            });
            cx.run_until_parked();
        };
        fs::remove_file(extra).unwrap();
        fs::write(&story, &first).unwrap();
        refresh(cx);
        view.update(cx, |v, cx| {
            let status = v.review_status().unwrap();
            assert_eq!(v.review.coverage.reviewed, 1);
            assert_eq!(v.review.coverage.changed, [0]);
            assert_eq!(status.missing_paths, ["extra"]);
            assert_eq!(v.review.coverage.changes(&status), 2);
            v.review.toggle_panel(Panel::Changes);
            cx.notify();
        });
        cx.run_until_parked();
        let visible = |cx: &mut gpui::TestAppContext| {
            gpui::VisualTestContext::from_window(window.into(), cx)
                .debug_bounds("review-changes-list")
                .is_some()
        };
        assert!(visible(cx));
        fs::write(&story, &base).unwrap();
        refresh(cx);
        view.read_with(cx, |v, _| {
            let status = v.review_status().unwrap();
            assert!(status.files.is_empty());
            assert_eq!(status.missing_paths, ["extra", "story"]);
            assert!(v.review.coverage.changed.is_empty());
        });
        assert!(visible(cx));
        press(window.into(), "escape", cx);
        assert!(!visible(cx));
        assert!(view.read_with(cx, |v, _| v.review.open));
    }
}
