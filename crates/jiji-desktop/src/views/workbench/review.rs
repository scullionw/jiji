//! Local, per-change review. The ledger is opened on demand and all
//! fingerprinting and persistence stay off the UI thread.
use std::sync::atomic::{AtomicBool, Ordering};

use gpui::{AnyElement, Role};
use jiji_core::review::{Action, Actor, Anchor, Document, Edit, NoteState, ReviewStore, Status, HUMAN};
use crate::app::DiffKey;
use crate::logic::split::{HunkPick, Selection, SplitPick};
use crate::theme::{theme, TEXT_S};
use crate::ui::{
    btn, h_flex, icon_btn, truncated, wrapped, IconName, InputEvent, NodeExt as _, ScrollY as _,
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

pub(super) struct Review {
    pub(super) open: bool,
    pub(super) only_pending: bool,
    key: Option<DiffKey>,
    doc: Option<Arc<Document>>,
    status: Option<Rc<Status>>,
    read: Option<Read>,
    saving: bool,
    error: Option<String>,
    notes: bool,
    note: Entity<TextInput>,
    compose: Option<(String, Option<Anchor>)>,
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
            notes: false,
            note,
            compose: None,
            focused_note: None,
        }
    }

    fn reset(&mut self) {
        self.key = None;
        self.read = None;
        self.saving = false;
        self.error = None;
        self.doc = None;
        self.status = None;
        self.compose = None;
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

    pub(super) fn toggle_review(&mut self, cx: &mut Context<Self>) {
        if self.header.tray != header::Tray::None
            || (!self.review.open && self.diff.review_reader().is_none())
        {
            return;
        }
        self.review.open = !self.review.open;
        self.review.only_pending = false;
        self.review.notes = false;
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
        } else if self.review.notes {
            self.review.notes = false;
            cx.notify();
        } else {
            self.toggle_review(cx);
        }
        true
    }

    pub(super) fn sync_review(&mut self, cx: &mut Context<Self>) {
        if !self.review.open {
            return;
        }
        let Some((key, reader)) = self.diff.review_reader() else {
            self.review.reset();
            return;
        };
        if self.review.key.as_ref() == Some(&key) {
            return;
        }
        self.review.reset();
        self.review.key = Some(key);
        let stop = Arc::new(AtomicBool::new(false));
        self.review.read = Some(Read(stop.clone()));
        let store = ReviewStore::new(self.app.read(cx).review_dir());
        let flag = stop.clone();
        let job = cx.background_spawn(async move {
            reader
                .review_document(&flag)?
                .map(|doc| store.status(&doc).map(|status| (doc, status)))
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
                        this.review.doc = Some(Arc::new(doc));
                        this.review.status = Some(Rc::new(status));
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
        let note = matches!(action, Action::Note { .. });
        let model = self.app.read(cx);
        let store = ReviewStore::new(model.review_dir());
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
            store.edit(host.backend_for(&key.repo), &key.id, &pinned, edit)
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
                        if note {
                            this.review.focused_note = status.notes.last().map(|n| n.id);
                        }
                        this.review.status = Some(Rc::new(status));
                        if note {
                            this.review.compose = None;
                            this.review.notes = true;
                        }
                        this.rebuild_tree(cx);
                    }
                    Err(err) => this.review.error = Some(err.to_string()),
                }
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
        if self.review.compose.is_some() && !self.review.note.read(cx).is_empty() {
            self.review.error =
                Some("Save or cancel your current note before starting another.".into());
        } else {
            self.review.error = None;
            self.review.notes = false;
            self.review.compose = Some((path, anchor));
            self.review
                .note
                .update(cx, |input, cx| input.set_text("", cx));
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
            self.review.notes = true;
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
        let Some((path, anchor)) = self.review.compose.clone() else {
            return;
        };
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
                let h = f
                    .hunks
                    .iter()
                    .find(|h| !h.owners.iter().any(|s| s == HUMAN))
                    .map(|h| h.number);
                self.review_jump(i, h.map(|hunk| Anchor { hunk, line: None }), cx);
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

    pub(super) fn render_review(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.review.open
            || self.diff.review_reader().is_none()
            || self.header.tray != header::Tray::None
        {
            return None;
        }
        let t = theme(cx);
        let status = self.review_status();
        let busy = self.review.read.is_some() || self.review.saving;
        let mut bar = h_flex().flex_wrap().gap(px(6.)).w_full();
        if let Some(status) = &status {
            let count = status.reviewed(HUMAN);
            let total = status.files.len();
            let pending = total > count;
            let partial = status
                .files
                .iter()
                .any(|f| f.hunks.iter().any(|h| h.owners.iter().any(|s| s == HUMAN)));
            let split = pending
                && (count > 0 || partial)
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
                        .selected(self.review.notes)
                        .tooltip(format!(
                            "Show all notes. Right-click a line to add a note ({})",
                            crate::shortcuts::display(cx, "⌘⇧L")
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.review.focused_note = None;
                            this.review.notes = !this.review.notes;
                            cx.notify();
                        })),
                )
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
                        this.review.reset();
                        this.sync_review(cx);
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
            panel = panel.child(div().text_color(t.danger).child(wrapped(err.clone())));
        }
        if let Some((path, anchor)) = &self.review.compose {
            let target = note_target(path, anchor.as_ref());
            panel = panel.child(
                h_flex()
                    .gap(px(6.))
                    .child(div().max_w(px(160.)).child(truncated(target)))
                    .child(div().min_w_0().flex_1().child(self.review.note.clone()))
                    .child(
                        btn("review-save", "Save")
                            .small()
                            .disabled(busy || self.review.note.read(cx).is_empty())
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
        if self.review.notes {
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
                    .filter(|n| Some(n.id) == first)
                    .chain(status.notes.iter().filter(|n| Some(n.id) != first));
                for n in notes {
                    let id = n.id;
                    let file = status.files.iter().position(|f| f.path == n.path);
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
