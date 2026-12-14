//! Regression search. Closing this overlay pauses at the last complete
//! observation. A script is never inferred from the checkout or restored.
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::time::Duration;
use gpui::{
    div, prelude::*, px, AnyView, App, ClipboardItem, Context, Entity, ScrollHandle, SharedString,
    Window,
};
use jiji_core::bisect::{Checkpoint, Mark, Range, Revision, Step};
use jiji_core::RepoBackend;

use crate::app::{app, bisect::Stage};
use crate::logic::text::counted;
use crate::theme::{theme, TEXT_S};
use crate::ui::{
    btn, focus::Trap, h_flex, input::field, selectable, v_flex, wrapped, InputEvent, TextInput,
};
use super::dialog;

struct Bisect {
    owner: gpui::Entity<crate::app::AppModel>,
    path: String,
    good: Entity<TextInput>,
    bad: Entity<TextInput>,
    range: Entity<TextInput>,
    script: Entity<TextInput>,
    saved: Option<Checkpoint>,
    stage: Option<Arc<Stage>>,
    active: Option<Arc<AtomicBool>>,
    output: String,
    error: Option<String>,
    scroll: ScrollHandle,
    trap: Trap,
}

impl Drop for Bisect {
    fn drop(&mut self) {
        self.cancel();
    }
}

enum Action {
    Start(Range, Option<Checkpoint>),
    Mark(Mark),
    Back,
    Recreate,
    Test { script: String, repeat: bool },
}

struct ResultStep {
    stage: Arc<Stage>,
    output: String,
    again: Option<String>,
}

fn advance(
    backend: &dyn RepoBackend,
    path: &Path,
    stage: Option<Arc<Stage>>,
    action: Action,
    cancel: &AtomicBool,
) -> Result<ResultStep, String> {
    let active = || stage.as_ref().ok_or("Start a search first.");
    let mut output = String::new();
    let mut again = None;
    let search = match action {
        Action::Start(range, saved) => backend.bisect(path, &range, saved.as_ref()),
        Action::Recreate => Ok(active()?.search.clone()),
        Action::Back => active()?.search.back(),
        Action::Mark(mark) => {
            let s = &active()?.search;
            let id = &s.current().ok_or("Search finished.")?.commit;
            s.mark(id, mark)
        }
        Action::Test { script, repeat } => {
            let s = active()?;
            let checkout = s
                .checkout
                .as_ref()
                .ok_or("No test checkout is available.")?;
            let result = checkout
                .run(&script, Duration::from_secs(600), cancel)
                .map_err(|e| e.to_string())?;
            let id = checkout.id();
            output = format!(
                "{}  ·  {}  ·  {}\n{}",
                &id[..12],
                result.mark.map_or("Stopped", Mark::label),
                result.status,
                result.output
            );
            let Some(mark) = result.mark else {
                return Ok(ResultStep {
                    stage: s.clone(),
                    output,
                    again: None,
                });
            };
            if repeat {
                again = Some(script);
            }
            s.search.mark(id, mark)
        }
    }
    .map_err(|e| e.to_string())?;
    if cancel.load(Ordering::Acquire) {
        return Err("Stopped. The previous step is unchanged.".into());
    }
    let stage = Stage::prepare(search);
    if stage.checkout.is_none() {
        again = None;
    }
    Ok(ResultStep {
        stage,
        output,
        again,
    })
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Bisect>| {
        let model = app(window, cx);
        let m = model.read(cx);
        let path = m.repo_path().unwrap_or_default();
        let commits = m.selected_commits();
        let stage = m.ui().bisect.clone();
        let saved = if stage.is_some() {
            None
        } else {
            m.saved_bisect(&path)
        };
        let mut input = |name: &'static str, hint: &'static str, value: &str| {
            let field = cx.new(|cx| TextInput::new(window, cx).label(name).placeholder(hint));
            field.update(cx, |i, cx| i.set_text(value, cx));
            field
        };
        let base = if commits.len() > 1 {
            commits.last().unwrap().as_str()
        } else {
            "trunk()"
        };
        let good = input("Good revision", "Known good", base);
        let bad = input(
            "Bad revision",
            "Known bad",
            commits.first().map_or("@", String::as_str),
        );
        let range = input("Bisect range", "Optional revset such as main..@", "");
        let script = input("Test command", "Enter a test command", "");
        for field in [&good, &bad, &range, &script] {
            cx.subscribe(field, |this, _, event, cx| match event {
                InputEvent::Submit if this.stage.is_none() => this.start(cx),
                InputEvent::Submit => this.run(false, cx),
                InputEvent::Cancel => dialog::dismiss(&this.owner, cx),
                InputEvent::Change => {
                    this.error = None;
                    cx.notify();
                }
                _ => {}
            })
            .detach();
        }
        let trap = Trap::new(cx);
        if stage.is_none() && saved.is_none() {
            good.update(cx, |f, cx| f.focus(window, cx));
        } else {
            trap.focus(window, cx);
        }
        Bisect {
            owner: app(window, cx),
            path,
            good,
            bad,
            range,
            script,
            saved,
            stage,
            active: None,
            output: String::new(),
            error: None,
            scroll: ScrollHandle::new(),
            trap,
        }
    })
    .into()
}

impl Bisect {
    fn cancel(&self) {
        if let Some(flag) = &self.active {
            flag.store(true, Ordering::Release);
        }
    }

    fn start(&mut self, cx: &mut Context<Self>) {
        if self.saved.is_some() {
            return;
        }
        let range = self.range.read(cx).text().trim();
        let scope = if range.is_empty() {
            Range::Between {
                good: self.good.read(cx).text().trim().into(),
                bad: self.bad.read(cx).text().trim().into(),
            }
        } else {
            Range::Revset(range.into())
        };
        self.act(Action::Start(scope, None), cx);
    }

    fn run(&mut self, repeat: bool, cx: &mut Context<Self>) {
        let script = self.script.read(cx).text().to_owned();
        if !script.trim().is_empty() {
            self.act(Action::Test { script, repeat }, cx);
        }
    }

    fn save(&mut self, stage: Option<Arc<Stage>>, cx: &mut Context<Self>) {
        self.owner
            .update(cx, |m, cx| m.set_bisect(&self.path, stage.clone(), cx));
        self.saved = None;
        self.stage = stage;
        self.error = None;
        self.output.clear();
        self.scroll.set_offset(Default::default());
        cx.notify();
    }

    fn act(&mut self, action: Action, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.active = Some(cancel.clone());
        let path = self.path.clone();
        let stage = self.stage.clone();
        let job = self.owner.read(cx).bg(cx, {
            let cancel = cancel.clone();
            move |host| {
                advance(
                    host.backend_for(&path),
                    Path::new(&path),
                    stage,
                    action,
                    &cancel,
                )
            }
        });
        self.script.update(cx, |i, cx| i.set_disabled(true, cx));
        self.error = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let _ = this.update(cx, |this, cx| {
                this.active = None;
                this.script.update(cx, |i, cx| i.set_disabled(false, cx));
                if cancel.load(Ordering::Acquire) {
                    this.error = Some("Stopped. The current decision was not recorded.".into());
                } else {
                    match result {
                        Ok(result) => {
                            this.save(Some(result.stage), cx);
                            this.output = result.output;
                            if let Some(script) = result.again {
                                this.act(
                                    Action::Test {
                                        script,
                                        repeat: true,
                                    },
                                    cx,
                                );
                            }
                        }
                        Err(e) => this.error = Some(e),
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn setup(&self, busy: bool, window: &Window, cx: &mut Context<Self>) -> gpui::Div {
        let t = theme(cx);
        if let Some(saved) = &self.saved {
            let scope = match &saved.range {
                Range::Revset(s) => s.clone(),
                Range::Between { good, bad } => format!("{good} .. {bad}"),
            };
            let count = counted(saved.answers.len(), "decision");
            let saved = saved.clone();
            let resume = btn("resume-bisect", "Resume")
                .primary()
                .disabled(busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.act(Action::Start(saved.range.clone(), Some(saved.clone())), cx);
                }));
            let forget = btn("discard-bisect", "Forget search")
                .disabled(busy)
                .on_click(cx.listener(|this, _, _, cx| this.save(None, cx)));
            return v_flex()
                .gap(px(12.))
                .child(wrapped(format!("Saved search  ·  {scope}  ·  {count}")))
                .child("Resume from the recorded operation with a fresh checkout. Commands stay blank.")
                .child(h_flex().gap(px(8.)).child(resume).child(forget));
        }
        let custom = !self.range.read(cx).text().trim().is_empty();
        let valid = custom || !self.good.read(cx).is_empty() && !self.bad.read(cx).is_empty();
        let start = btn("start-bisect", "Start")
            .primary()
            .disabled(!valid || busy)
            .on_click(cx.listener(|this, _, _, cx| this.start(cx)));
        v_flex()
            .gap(px(9.))
            .child(wrapped(
                "Find the first bad commit in a history where the regression \
                 stays present once introduced.",
            ))
            .child(
                h_flex()
                    .gap(px(10.))
                    .opacity(if custom { 0.55 } else { 1. })
                    .child("Good")
                    .child(field(&self.good, window, cx).flex_1())
                    .child("Bad")
                    .child(field(&self.bad, window, cx).flex_1()),
            )
            .child(
                h_flex()
                    .gap(px(10.))
                    .child("Range")
                    .child(field(&self.range, window, cx).flex_1()),
            )
            .child(div().text_color(t.text2).child(wrapped(
                "A range overrides both endpoints. Its heads are assumed bad and \
                 the parents of its roots good.",
            )))
            .child(wrapped(
                "Test each candidate in a disposable folder. Your working copy \
                 stays in place. Only run commands in code you trust.",
            ))
            .child(h_flex().justify_end().child(start))
    }

    fn revision(&self, r: &Revision, label: &str, busy: bool) -> gpui::Div {
        let (path, id) = (self.path.clone(), r.commit.clone());
        let key = SharedString::from(format!("show-{label}-{id}"));
        let title = if r.title.is_empty() {
            "(no description)"
        } else {
            r.title.as_str()
        };
        let suffix = if r.conflict { "  ·  conflict" } else { "" };
        h_flex()
            .gap(px(8.))
            .child(div().flex_1().min_w_0().child(wrapped(format!(
                "{label}  ·  {}  {}  {title}{suffix}",
                r.change,
                &id[..12]
            ))))
            .child(
                btn(key, "Show diff")
                    .small()
                    .disabled(busy)
                    .on_click(move |_, window, cx| {
                        app(window, cx).update(cx, |m, cx| {
                            m.close_overlay(cx);
                            m.open_target(&path, id.clone(), None, cx);
                        });
                    }),
            )
    }
}

impl Render for Bisect {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let busy = self.active.is_some();
        let mut bar = dialog::heading("Bisect", cx);
        let mut body = v_flex()
            .flex_shrink_0()
            .gap(px(10.))
            .p(px(16.))
            .text_size(px(TEXT_S));
        if let Some(flag) = &self.active {
            bar = bar.child("Working…").child(
                btn("bisect-stop", "Stop")
                    .disabled(flag.load(Ordering::Acquire))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel();
                        cx.notify();
                    })),
            );
        }
        if let Some(message) = &self.error {
            body = body.child(div().text_color(t.danger).child(wrapped(message.clone())));
        }
        if let Some(stage) = &self.stage {
            let answers = &stage.search.checkpoint().answers;
            if !busy {
                bar = bar
                    .child(
                        btn("bisect-back", "Back")
                            .disabled(answers.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.act(Action::Back, cx))),
                    )
                    .child(
                        btn("bisect-end", "End search")
                            .tooltip(
                                "Forget the search and remove the temporary checkout unless kept",
                            )
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.save(None, cx);
                                dialog::close(window, cx);
                            })),
                    );
            }
            let total = stage.search.total();
            match stage.search.step() {
                Step::Done { bad, uncertain } => {
                    let title = if bad.is_empty() {
                        "No bad commit identified."
                    } else if uncertain.is_empty() {
                        "Found the first bad revision in each affected line of history."
                    } else {
                        "Skipped revisions may have introduced the regression earlier."
                    };
                    body = body.child(wrapped(title));
                    for r in bad {
                        body = body.child(self.revision(r, "Bad", busy));
                    }
                    for r in uncertain {
                        body = body.child(self.revision(r, "Skipped", busy));
                    }
                }
                Step::Test {
                    candidate,
                    remaining,
                } => {
                    body = body
                        .child(div().text_color(t.text2).child(format!(
                            "{} in range  ·  {} remaining to consider  ·  step {}",
                            counted(total, "commit"),
                            remaining,
                            answers.len() + 1
                        )))
                        .child(self.revision(candidate, "Test", busy));
                    let mut actions = h_flex().gap(px(8.));
                    for mark in [Mark::Good, Mark::Bad, Mark::Skip] {
                        actions =
                            actions.child(btn(mark.label(), mark.label()).disabled(busy).on_click(
                                cx.listener(move |this, _, _, cx| this.act(Action::Mark(mark), cx)),
                            ));
                    }
                    body = body.child(actions);
                    if let Some(issue) = &stage.issue {
                        body =
                            body.child(div().text_color(t.danger).child(wrapped(issue.clone())))
                                .child(
                                    btn("bisect-retry", "Retry checkout")
                                        .disabled(busy)
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.act(Action::Recreate, cx)
                                        })),
                                );
                    }
                    if let Some(folder) = &stage.checkout {
                        let path = folder.directory().to_string_lossy().into_owned();
                        let copy = path.clone();
                        let kept = folder.kept();
                        let note = if kept {
                            "This folder will remain in temporary storage after this step."
                        } else {
                            "This folder and any edits are removed at the next step or \
                             when the tab closes. Keep it first to retain edits."
                        };
                        let run_hint = "Tests run with your permissions. Exit 0 marks Good, \
                            125 skips, 127 stops. Other exit codes mark Bad. Close to pause.";
                        body = body.child(
                            v_flex()
                                .gap(px(7.))
                                .border_t_1()
                                .border_color(t.border2)
                                .pt(px(9.))
                                .child(
                                    h_flex()
                                        .gap(px(6.))
                                        .child(if kept {
                                            "Kept checkout"
                                        } else {
                                            "Temporary checkout"
                                        })
                                        .child(div().flex_1())
                                        .child(btn("bisect-copy", "Copy path").small().on_click(
                                            move |_, _, cx| {
                                                cx.write_to_clipboard(ClipboardItem::new_string(
                                                    copy.clone(),
                                                ))
                                            },
                                        ))
                                        .child(btn("bisect-terminal", "Terminal").small().on_click(
                                            {
                                                let path = path.clone();
                                                move |_, window, cx| {
                                                    app(window, cx).update(cx, |m, cx| {
                                                        m.open_in_terminal(&path, cx)
                                                    })
                                                }
                                            },
                                        ))
                                        .child(
                                            btn("bisect-keep", "Keep folder")
                                                .small()
                                                .disabled(kept)
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    if let Some(folder) = this
                                                        .stage
                                                        .as_ref()
                                                        .and_then(|s| s.checkout.as_ref())
                                                    {
                                                        folder.keep();
                                                        cx.notify();
                                                    }
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_color(t.text2)
                                        .child(selectable("bisect-folder", path).wrap()),
                                )
                                .child(wrapped(note)),
                        );
                        let empty = self.script.read(cx).text().trim().is_empty();
                        body = body
                            .child(
                                h_flex()
                                    .gap(px(6.))
                                    .child(field(&self.script, window, cx).flex_1())
                                    .child(
                                        btn("test-once", "Run once")
                                            .disabled(busy || empty)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.run(false, cx)),
                                            ),
                                    )
                                    .child(
                                        btn("test-all", "Run to end")
                                            .primary()
                                            .disabled(busy || empty)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.run(true, cx)),
                                            ),
                                    ),
                            )
                            .child(div().text_color(t.text2).child(wrapped(run_hint)));
                    }
                }
            }
            if !self.output.is_empty() {
                body = body.child(
                    div()
                        .border_t_1()
                        .border_color(t.border2)
                        .pt(px(8.))
                        .font_family(t.mono.clone())
                        .child(selectable("bisect-output", self.output.clone()).wrap()),
                );
            }
            if !answers.is_empty() {
                let history = answers
                    .iter()
                    .rev()
                    .take(32)
                    .map(|(id, m)| format!("{} {}", &id[..12], m.label()))
                    .collect::<Vec<_>>()
                    .join("  ·  ");
                body = body.child(
                    div()
                        .text_color(t.text2)
                        .child(wrapped(format!("Latest decisions  ·  {history}"))),
                );
            }
        } else {
            body = body.child(self.setup(busy, window, cx));
        }
        dialog::show(
            dialog::panel(bar, body, &self.scroll, window, cx),
            &self.trap,
            cx,
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{install, jj_repo, press, scratch};
    use gpui::TestAppContext;
    use jiji_core::JjBackend;

    #[gpui::test]
    fn tests_stop_on_127_and_run_to_the_first_bad_revision_without_moving_at(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("bisect");
        let path = jj_repo(&dir, "work");
        let root = Path::new(&path);
        let b = JjBackend::default();
        for i in 0..=6 {
            std::fs::write(root.join("version"), format!("{i}\n")).unwrap();
            let wc = b.refresh(root).unwrap().working_copy;
            b.describe(root, &wc, &format!("Version {i}")).unwrap();
            if i == 0 {
                b.create_bookmark(root, "stable", &wc).unwrap();
            }
            if i != 6 {
                b.new_change(root, &wc).unwrap();
            }
        }
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(path.clone(), cx));
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        cx.run_until_parked();
        press(keys, "cmd-k", cx);
        cx.simulate_input(keys, "bisect");
        press(keys, "enter", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Bisect>())
            .unwrap()
            .unwrap();
        panel.update(cx, |p, cx| {
            p.range.update(cx, |f, cx| f.set_text("stable..@", cx));
            p.start(cx);
        });
        cx.run_until_parked();
        panel.update(cx, |p, cx| {
            assert!(p.error.is_none(), "{:?}", p.error);
            assert_eq!(p.stage.as_ref().unwrap().search.total(), 6);
            p.script.update(cx, |f, cx| f.set_text("exit 127", cx));
            p.run(true, cx);
        });
        cx.run_until_parked();
        panel.update(cx, |p, cx| {
            assert!(p.output.contains("Stopped"));
            assert!(p
                .stage
                .as_ref()
                .unwrap()
                .search
                .checkpoint()
                .answers
                .is_empty());
            p.script
                .update(cx, |f, cx| f.set_text("test $(cat version) -lt 4", cx));
            p.run(true, cx);
        });
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            assert!(p.active.is_none());
            let stage = p.stage.as_ref().unwrap();
            let Step::Done { bad, uncertain } = stage.search.step() else {
                panic!("{:?} {:?}", p.error, stage);
            };
            assert_eq!(bad[0].title, "Version 4");
            assert!(uncertain.is_empty());
        });
        model.read_with(cx, |m, _| assert!(m.saved_bisect(&path).is_some()));
        assert_eq!(
            std::fs::read_to_string(root.join("version")).unwrap(),
            "6\n"
        );
        panel.update(cx, |p, cx| p.save(None, cx));
        model.read_with(cx, |m, _| assert!(m.saved_bisect(&path).is_none()));
    }
}
