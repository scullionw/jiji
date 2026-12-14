//! Review a specific Gerrit destination and set of patch sets. Reading
//! the graph never launches jj or asks a remote for a patch.
use gpui::{
    div, prelude::*, px, AnyView, App, Context, Entity, ScrollHandle, SharedString, Window,
};
use jiji_core::gerrit::{Action, Outcome, Preview, Request};
use jiji_core::snapshot::MutationOutcome;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

use super::dialog;
use crate::app::app;
use crate::logic::text::counted;
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::NodeExt as _;
use crate::ui::{
    btn, focus::Trap, h_flex, input::field, selectable, v_flex, wrapped, InputEvent, TextInput,
};

struct Gerrit {
    owner: gpui::Entity<crate::app::AppModel>,
    root: String,
    revision: String,
    update: bool,
    remote: Entity<TextInput>,
    branch: Entity<TextInput>,
    number: Entity<TextInput>,
    preview: Option<Preview>,
    reading: Option<Arc<AtomicBool>>,
    writing: bool,
    done: Option<Outcome>,
    error: Option<String>,
    trap: Trap,
    scroll: ScrollHandle,
}

impl Drop for Gerrit {
    fn drop(&mut self) {
        self.cancel_read();
    }
}

pub fn build(update: bool, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Gerrit>| {
        let model = app(window, cx);
        let m = model.read(cx);
        let target = m.snapshot().and_then(|s| s.gerrit.clone());
        let revision = m
            .ui()
            .selected_node
            .as_ref()
            .and_then(|id| {
                m.snapshot()?
                    .nodes
                    .iter()
                    .find(|n| &n.id == id)
                    .map(|n| n.commit_id.clone())
            })
            .unwrap_or_default();
        let root = m.repo_path().unwrap_or_default();
        let mut input = |name: &'static str, hint: &'static str, text: &str| {
            cx.new(|cx| {
                TextInput::new(window, cx)
                    .label(name)
                    .placeholder(hint)
                    .with_text(text)
            })
        };
        let remote = input(
            "Gerrit remote",
            "Remote",
            target.as_ref().map_or("", |t| &t.remote),
        );
        let branch = input(
            "Target branch",
            "Target branch",
            target.as_ref().map_or("", |t| &t.branch),
        );
        let number = input("Gerrit number", "Tracked number", "");
        for input in [&remote, &branch, &number] {
            cx.subscribe_in(input, window, |this, _, event, _, cx| match event {
                InputEvent::Change => {
                    this.cancel_read();
                    this.preview = None;
                    this.error = None;
                    cx.notify();
                }
                InputEvent::Cancel => dialog::dismiss(&this.owner, cx),
                InputEvent::Submit => this.check(cx),
                _ => {}
            })
            .detach();
        }
        let trap = Trap::new(cx);
        trap.focus(window, cx);
        let mut this = Gerrit {
            owner: app(window, cx),
            root,
            revision,
            update,
            remote,
            branch,
            number,
            trap,
            reading: None,
            writing: false,
            done: None,
            preview: None,
            error: None,
            scroll: ScrollHandle::new(),
        };
        if target.is_some() {
            this.check(cx);
        }
        this
    })
    .into()
}

impl Gerrit {
    fn cancel_read(&mut self) {
        if let Some(cancel) = self.reading.take() {
            cancel.store(true, Ordering::Release);
        }
    }

    fn request(&self, cx: &App) -> Result<Request, String> {
        let value = |input: &Entity<TextInput>| {
            let text = input.read(cx).text().trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        if self.revision.is_empty() {
            return Err("Select a local change first.".into());
        }
        let action = if self.update {
            let number = value(&self.number)
                .map(|s| {
                    s.trim_start_matches('#')
                        .parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0)
                        .ok_or_else(|| "Enter a positive Gerrit change number.".to_owned())
                })
                .transpose()?;
            Action::Update { number }
        } else {
            Action::Upload
        };
        Ok(Request {
            revision: jiji_core::inspect::id_revset(&self.revision),
            remote: value(&self.remote),
            branch: value(&self.branch),
            action,
        })
    }

    fn check(&mut self, cx: &mut Context<Self>) {
        if self.writing || self.done.is_some() {
            return;
        }
        self.cancel_read();
        self.preview = None;
        self.error = None;
        cx.notify();
        let request = match self.request(cx) {
            Ok(request) => request,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        self.reading = Some(cancel.clone());
        let model = self.owner.clone();
        let m = model.read(cx);
        let data = m.store.dir().to_owned();
        let root = self.root.clone();
        let task = m.bg(cx, {
            let flag = cancel.clone();
            move |host| {
                host.backend_for(&root).preview_gerrit(
                    Path::new(&root),
                    &data,
                    &request,
                    !host.forge.api.offline(),
                    &flag,
                )
            }
        });
        cx.spawn(async move |this, cx| {
            let answer = task.await;
            let _ = this.update(cx, |this, cx| {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                this.reading = None;
                match answer {
                    Ok(p) => this.preview = Some(p),
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.preview.clone() else {
            return;
        };
        if self.writing || self.done.is_some() || !plan.blockers.is_empty() || plan.up_to_date {
            return;
        }
        let model = self.owner.clone();
        let m = model.read(cx);
        if m.repo_path().as_ref() != Some(&self.root) {
            self.error = Some("Repository changed. Reopen the Gerrit preview.".into());
            self.preview = None;
            cx.notify();
            return;
        }
        let network = !m.host.forge.api.offline();
        let data = m.store.dir().to_owned();
        let (send, recv) = mpsc::sync_channel(1);
        self.writing = true;
        let task = model.update(cx, |m, cx| {
            m.mutate(cx, move |backend, path| {
                let done =
                    backend.run_gerrit(path, &data, &plan, network, &AtomicBool::new(false))?;
                let outcome = MutationOutcome {
                    summary: done.summary.clone(),
                    operation_id: done.operation.clone(),
                    target_change: None,
                };
                let _ = send.send(done);
                Ok(outcome)
            })
        });
        // Closing the dialog can cancel a read. A confirmed upload may
        // already be accepted by Gerrit and must finish verifying.
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.writing = false;
                this.preview = None;
                this.scroll.set_offset(Default::default());
                match result {
                    Ok(_) => this.done = recv.try_recv().ok(),
                    Err(e) => this.error = Some(e.message),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for Gerrit {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let mut bar = dialog::heading(
            if self.update {
                "Update from Gerrit"
            } else {
                "Upload to Gerrit"
            },
            cx,
        );
        let mut body = v_flex().gap(px(12.)).p(px(16.)).text_size(px(TEXT_S));
        if let Some(done) = &self.done {
            bar = bar.child(
                btn("gerrit-done", "Done")
                    .primary()
                    .on_click(|_, window, cx| dialog::close(window, cx)),
            );
            body = body.child(wrapped(done.summary.clone()));
            for (i, url) in done.links.iter().enumerate() {
                let link = url.clone();
                body = body.child(
                    h_flex()
                        .gap(px(8.))
                        .child(div().flex_1().min_w_0().child(
                            selectable(SharedString::from(format!("url-{i}")), url.clone()).wrap(),
                        ))
                        .child(
                            btn(
                                SharedString::from(format!("open-link-{i}")),
                                "Open review ↗",
                            )
                            .ghost()
                            .on_click(move |_, _, cx| crate::open_url(cx, &link)),
                        ),
                );
            }
            for note in &done.warnings {
                body = body.child(div().text_color(t.warn).child(wrapped(note.clone())));
            }
        } else if !self.writing {
            let mut inputs = h_flex()
                .gap(px(8.))
                .child(field(&self.remote, window, cx).flex_1().min_w_0())
                .child(field(&self.branch, window, cx).flex_1().min_w_0());
            if self.update {
                inputs = inputs.child(field(&self.number, window, cx).flex_1().min_w_0());
            }
            body =
                body.child(div().text_color(t.text3).text_size(px(TEXT_XS)).child(
                    if self.update {
                        "Remote · Target branch · Gerrit change number (optional)"
                    } else {
                        "Remote · Target branch"
                    },
                ))
                .child(inputs);
            if self.reading.is_some() {
                bar = bar.child("Checking patch sets…");
            } else {
                bar = bar.child(
                    btn("gerrit-preview", "Preview")
                        .on_click(cx.listener(|this, _, _, cx| this.check(cx))),
                );
            }
        } else {
            bar = bar.child(if self.update {
                "Updating…"
            } else {
                "Uploading…"
            });
        }
        if let Some(e) = &self.error {
            body = body.child(
                div()
                    .id("gerrit-error")
                    .alert(e.clone())
                    .text_color(t.danger)
                    .child(wrapped(e.clone())),
            );
        }
        if let Some(plan) = &self.preview {
            body = body.child(
                h_flex()
                    .gap(px(8.))
                    .child(format!("{} → {}", plan.target.remote, plan.target.branch))
                    .child(
                        div()
                            .text_color(t.text3)
                            .child(counted(plan.changes.len(), "change")),
                    ),
            );
            for (i, c) in plan.changes.iter().enumerate() {
                let mut row = v_flex()
                    .gap(px(4.))
                    .border_t_1()
                    .border_color(t.border2)
                    .pt(px(8.));
                let label = match (&c.known, &c.latest) {
                    (Some(old), Some(new)) if old != new => format!(
                        "{} · Patch set {} → {}",
                        new.number, old.version, new.version
                    ),
                    (_, Some(patch)) => format!("{} · Patch set {}", patch.number, patch.version),
                    _ => "New here".to_string(),
                };
                let mut line = h_flex()
                    .gap(px(8.))
                    .child(
                        div()
                            .text_color(t.text2)
                            .font_family(t.mono.clone())
                            .child(c.change[..8].to_string()),
                    )
                    .child(div().flex_1().min_w_0().child(wrapped(c.title.clone())));
                if let Some(link) = &c.link {
                    let url = link.clone();
                    line = line.child(
                        btn(
                            SharedString::from(format!("change-{i}")),
                            format!("{label} ↗"),
                        )
                        .ghost()
                        .on_click(move |_, _, cx| crate::open_url(cx, &url)),
                    );
                } else {
                    line = line.child(div().text_color(t.text2).child(label));
                }
                if !self.update && !self.writing && c.known != c.latest {
                    let revision = c.commit.clone();
                    line = line.child(
                        btn(SharedString::from(format!("update-{i}")), "Review update…").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.revision = revision.clone();
                                this.update = true;
                                this.check(cx);
                            }),
                        ),
                    );
                }
                row = row.child(line).child(
                    div()
                        .font_family(t.mono.clone())
                        .text_color(t.text3)
                        .text_size(px(TEXT_XS))
                        .child(
                            selectable(
                                SharedString::from(format!("gerrit-id-{i}")),
                                c.gerrit_id.clone(),
                            )
                            .wrap(),
                        ),
                );
                body = body.child(row);
            }
            if let Some(incoming) = &plan.incoming {
                body = body
                    .child(div().text_color(t.text2).child(wrapped(format!(
                        "Incoming description · {} to rebase",
                        counted(incoming.descendants, "descendant")
                    ))))
                    .child(
                        selectable(
                            "gerrit-incoming",
                            incoming.description.trim_end().to_owned(),
                        )
                        .wrap(),
                    );
                for path in &incoming.paths {
                    body = body.child(
                        div()
                            .font_family(t.mono.clone())
                            .child(wrapped(path.clone())),
                    );
                }
                if incoming.more_paths > 0 {
                    body = body.child(format!("… {} more", incoming.more_paths));
                }
            }
            for warning in &plan.warnings {
                body = body.child(div().text_color(t.warn).child(wrapped(warning.clone())));
            }
            for (index, blocker) in plan.blockers.iter().enumerate() {
                body = body.child(
                    div()
                        .id(("gerrit-blocked", index))
                        .alert(blocker.clone())
                        .text_color(t.danger)
                        .child(wrapped(blocker.clone())),
                );
            }
            if plan.up_to_date {
                body = body.child(
                    div()
                        .text_color(t.ok)
                        .child("The recorded patch sets are current."),
                );
            } else if !self.writing && plan.blockers.is_empty() {
                let label = match &plan.incoming {
                    Some(incoming) if incoming.replaces_local => "Replace local edits",
                    Some(_) => "Apply patch set",
                    None if plan.unverified_first_upload => "Retry after checking Gerrit",
                    None => "Upload stack",
                };
                bar = bar.child(
                    btn("gerrit-apply", label)
                        .primary()
                        .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
                );
            }
        }
        let panel = dialog::panel(bar, body, &self.scroll, window, cx).on_key_down(cx.listener(
            |this, event: &gpui::KeyDownEvent, _, cx| {
                if crate::shortcuts::primary(event.keystroke.modifiers).platform
                    && event.keystroke.key == "enter"
                {
                    cx.stop_propagation();
                    if let Some(plan) = &this.preview {
                        // A retry needs an explicit click on the confirmation.
                        if !plan.unverified_first_upload {
                            this.apply(cx);
                        }
                    } else {
                        this.check(cx);
                    }
                }
            },
        ));
        dialog::show(panel, &self.trap, cx)
    }
}
