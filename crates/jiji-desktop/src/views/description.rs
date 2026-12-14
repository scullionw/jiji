//! A local suggestion first. A model receives a bounded, visible sample
//! only when the user asks. Suggestions always go through Describe.
use gpui::{div, prelude::*, px, AnyView, App, Context, ScrollHandle, Window};
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use super::dialog;
use crate::app::{app, AppModel, UiIntent};
use crate::host::describe::{self, Provider, Sample, Suggestion};
use crate::logic::inspect::find_node;
use crate::theme::{theme, TEXT_S};
use crate::ui::{btn, focus::Trap, h_flex, selectable, v_flex, wrapped};

const ORDER: &str = "description.providers";
struct Draft {
    owner: gpui::Entity<crate::app::AppModel>,
    root: String,
    id: String,
    sample: Option<Sample>,
    providers: Vec<Provider>,
    offline: bool,
    names_only: bool,
    answer: Option<Suggestion>,
    cancel: Arc<AtomicBool>,
    running: bool,
    error: Option<String>,
    scroll: ScrollHandle,
    trap: Trap,
}

impl Drop for Draft {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Draft>| {
        let model = app(window, cx);
        let m = model.read(cx);
        let root = m.repo_path().unwrap_or_default();
        let id = m.ui().selected_node.clone().unwrap_or_default();
        let operation = m
            .snapshot()
            .and_then(|s| s.operations.first())
            .map(|op| op.id.clone())
            .unwrap_or_default();
        let offline = m.host.forge.api.offline();
        let mut providers = Vec::new();
        for p in m.store.pref::<Vec<Provider>>(ORDER).unwrap_or_default() {
            if !providers.contains(&p) && (!offline || !p.external()) {
                providers.push(p);
            }
        }
        let cancel = Arc::new(AtomicBool::new(false));
        let trap = Trap::new(cx);
        trap.focus(window, cx);
        let task = model.read(cx).bg(cx, {
            let (path, id, cancel) = (root.clone(), id.clone(), cancel.clone());
            move |host| {
                let reader = host
                    .backend_for(&path)
                    .diff_session(Path::new(&path), &operation, None, &id, false)
                    .map_err(|e| e.to_string())?
                    .ok_or("Open a jj change to generate a description.")?;
                describe::sample(&reader, &cancel)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(sample) => this.sample = Some(sample),
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
        Draft {
            owner: app(window, cx),
            root,
            id,
            sample: None,
            providers,
            offline,
            names_only: false,
            answer: None,
            cancel,
            running: false,
            error: None,
            scroll: ScrollHandle::new(),
            trap,
        }
    })
    .into()
}

impl Draft {
    fn reset(&mut self, cx: &mut Context<Self>) {
        self.answer = None;
        self.error = None;
        cx.notify();
    }

    fn valid(&self, model: &AppModel) -> bool {
        model.repo_path().as_ref() == Some(&self.root)
            && model.ui().selected_node.as_ref() == Some(&self.id)
            && model
                .snapshot()
                .and_then(|s| find_node(s, &self.id))
                .is_some_and(|node| {
                    self.sample
                        .as_ref()
                        .is_some_and(|s| s.commit.starts_with(&node.commit_id))
                })
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        let model = self.owner.clone();
        let Some(sample) = self.sample.as_ref() else {
            return;
        };
        if self.running {
            return;
        }
        if !self.valid(model.read(cx)) {
            self.error = Some("The selected version changed. Reopen Generate description.".into());
            cx.notify();
            return;
        }
        let commit = sample.commit.clone();
        let text = self
            .answer
            .as_ref()
            .map_or(&sample.summary, |s| &s.description)
            .clone();
        model.update(cx, |m, cx| {
            m.close_overlay(cx);
            m.send_intent(UiIntent::UseDescription { commit, text }, cx);
        });
    }

    fn generate(&mut self, cx: &mut Context<Self>) {
        if self.running || self.providers.is_empty() {
            return;
        }
        let Some(sample) = &self.sample else {
            return;
        };
        let model = self.owner.clone();
        if !self.valid(model.read(cx)) {
            self.error = Some("The selected version changed. Reopen Generate description.".into());
            cx.notify();
            return;
        }
        let offline = self.offline;
        let order = self.providers.clone();
        let prompt = if self.names_only {
            &sample.list
        } else {
            &sample.prompt
        }
        .clone();
        let local = sample.summary.clone();
        self.reset(cx);
        self.running = true;
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let task = model.read(cx).bg(cx, move |_| {
            describe::generate(&order, &prompt, &local, offline, &cancel)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.running = false;
                this.scroll.set_offset(Default::default());
                if !this.cancel.load(Ordering::Acquire) {
                    match result {
                        Ok(s) => this.answer = Some(s),
                        Err(e) => this.error = Some(e),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn toggle(&mut self, provider: Provider, cx: &mut Context<Self>) {
        if self.running || self.offline && provider.external() {
            return;
        }
        if self.providers.contains(&provider) {
            self.providers.retain(|p| *p != provider);
        } else {
            self.providers.push(provider);
        }
        if !self.offline {
            self.owner.update(cx, |m, _| {
                if !m.is_demo(&self.root) {
                    m.store.set_pref(ORDER, &self.providers);
                }
            });
        }
        self.reset(cx);
    }
}

impl Render for Draft {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let mut bar = dialog::heading("Generate description", cx);
        let mut body = v_flex()
            .flex_shrink_0()
            .p(px(16.))
            .gap(px(10.))
            .text_size(px(TEXT_S));
        if let Some(error) = &self.error {
            body = body.child(div().text_color(t.danger).child(wrapped(error.clone())));
        }
        if let Some(sample) = &self.sample {
            let (via, text) = self
                .answer
                .as_ref()
                .map_or(("Local summary", &sample.summary), |s| {
                    (s.via, &s.description)
                });
            bar = bar.child(
                btn("draft-use", "Use in editor")
                    .primary()
                    .disabled(self.running)
                    .tooltip("Replace the draft as one undoable edit (⌘↵)")
                    .on_click(cx.listener(|this, _, _, cx| this.apply(cx))),
            );
            body = body
                .child(div().text_color(t.text2).child(format!(
                    "{}  ·  {via}  ·  Review before saving",
                    &sample.commit[..12]
                )))
                .child(
                    div()
                        .p(px(10.))
                        .bg(t.bg1)
                        .child(selectable("draft-text", text.clone()).wrap()),
                );
            if let Some(answer) = &self.answer {
                for note in &answer.notes {
                    body = body.child(div().text_color(t.text2).child(wrapped(note.clone())));
                }
            }
            body = body.child(
                div()
                    .border_t_1()
                    .border_color(t.border2)
                    .pt(px(12.))
                    .child("Optional providers"),
            );
            let mut row = h_flex().gap(px(6.)).flex_wrap();
            for (i, provider) in Provider::ALL.into_iter().enumerate() {
                if provider == Provider::Apple && !cfg!(target_os = "macos") {
                    continue;
                }
                let rank = self.providers.iter().position(|p| *p == provider);
                let label = match rank {
                    Some(i) => format!("{}. {}", i + 1, provider.name()),
                    None => provider.name().into(),
                };
                row = row.child(
                    btn(("draft-provider", i), label)
                        .on(rank.is_some())
                        .disabled(self.running || self.offline && provider.external())
                        .on_click(cx.listener(move |this, _, _, cx| this.toggle(provider, cx))),
                );
            }
            body = body.child(row);
            let hint = if self.offline {
                "Offline. External providers are disabled."
            } else {
                "Select providers in fallback order. Click again to remove one. Local summary is always available."
            };
            body = body.child(div().text_color(t.text2).child(wrapped(hint)));
            if !self.providers.is_empty() {
                let external = self.providers.iter().any(|p| p.external());
                let order = self
                    .providers
                    .iter()
                    .map(|p| p.name())
                    .collect::<Vec<_>>()
                    .join(" → ");
                let privacy = if external {
                    "Each enabled CLI may send the sample below to its service using your account. Review it for sensitive information first."
                } else {
                    "Use the on-device model if available. The prompt stays on this Mac."
                };
                body = body.child(wrapped(format!("{order}  ·  {privacy}")));
                let prompt = if self.names_only {
                    &sample.list
                } else {
                    &sample.prompt
                };
                let mut row = h_flex()
                    .gap(px(8.))
                    .flex_wrap()
                    .child(
                        btn("draft-paths", "Names only")
                            .on(self.names_only)
                            .disabled(self.running)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.names_only = !this.names_only;
                                this.reset(cx);
                            })),
                    )
                    .child(div().flex_1().text_color(t.text2).child(format!(
                        "{} bytes  ·  {} paths omitted",
                        prompt.len(),
                        sample.skipped
                    )));
                if self.running {
                    row = row.child(btn("draft-stop", "Stop").on_click(
                        cx.listener(|this, _, _, _| this.cancel.store(true, Ordering::Release)),
                    ));
                } else {
                    row = row.child(
                        btn(
                            "draft-generate",
                            if external {
                                "Send sample and generate"
                            } else {
                                "Generate on device"
                            },
                        )
                        .on_click(cx.listener(|this, _, _, cx| this.generate(cx))),
                    );
                }
                body = body.child(row).child(
                    div()
                        .font_family(t.mono.clone())
                        .text_color(t.text2)
                        .child(selectable("draft-prompt", prompt.clone()).wrap()),
                );
            }
        } else if self.error.is_none() {
            body = body.child("Preparing a local summary…");
        }
        let panel = dialog::panel(bar, body, &self.scroll, window, cx).on_key_down(cx.listener(
            |this, event: &gpui::KeyDownEvent, _, cx| {
                if crate::shortcuts::primary(event.keystroke.modifiers).platform
                    && event.keystroke.key == "enter"
                {
                    cx.stop_propagation();
                    this.apply(cx);
                }
            },
        ));
        dialog::show(panel, &self.trap, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{install, jj_repo, press, scratch};
    use gpui::TestAppContext;

    #[gpui::test]
    fn a_suggestion_is_undoable_in_the_editor_and_never_auto_saved(cx: &mut TestAppContext) {
        let dir = scratch("description-editor");
        let path = jj_repo(&dir, "work");
        std::fs::write(Path::new(&path).join("schedule.rs"), "let last = 7;\n").unwrap();
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(path.clone(), cx));
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        cx.run_until_parked();
        model.update(cx, |m, cx| m.send_intent(UiIntent::Describe, cx));
        cx.run_until_parked();
        cx.simulate_input(keys, "Human draft");
        press(keys, "cmd-k", cx);
        cx.simulate_input(keys, "generate description");
        press(keys, "enter", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Draft>())
            .unwrap()
            .unwrap();
        panel.read_with(cx, |p, _| {
            assert!(p.providers.is_empty());
            assert!(p.error.is_none(), "{:?}", p.error);
            assert_eq!(p.sample.as_ref().unwrap().summary, "Add schedule.rs");
        });
        press(keys, "cmd-enter", cx);
        model.read_with(cx, |m, _| {
            assert!(m.overlay.is_none());
            let snap = m.snapshot().unwrap();
            assert_eq!(find_node(snap, &snap.working_copy).unwrap().description, "");
        });
        press(keys, "cmd-z cmd-enter", cx);
        model.read_with(cx, |m, _| {
            let snap = m.snapshot().unwrap();
            assert_eq!(
                find_node(snap, &snap.working_copy).unwrap().description,
                "Human draft"
            );
        });
    }
}
