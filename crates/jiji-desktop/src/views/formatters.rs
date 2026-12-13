//! Display effective fix tools before executing anything. A closed
//! dialog cancels work, including children waiting on a formatter.
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};

use gpui::{div, prelude::*, px, AnyView, App, Context, ScrollHandle, SharedString, Window};
use jiji_core::formatting::{Plan, Report};

use super::dialog;
use crate::app::app;
use crate::logic::text::counted;
use crate::theme::{theme, TEXT_S};
use crate::ui::{btn, focus::Trap, h_flex, selectable, v_flex, wrapped};

struct Formatters {
    owner: gpui::Entity<crate::app::AppModel>,
    path: String,
    plan: Option<Plan>,
    running: Option<Arc<AtomicBool>>,
    report: Option<Report>,
    error: Option<String>,
    scroll: ScrollHandle,
    trap: Trap,
}

impl Drop for Formatters {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Formatters>| {
        let model = app(window, cx);
        let m = model.read(cx);
        let path = m.repo_path().unwrap_or_default();
        let commits = m.selected_commits();
        let task = m.bg(cx, {
            let path = path.clone();
            move |host| {
                host.backend_for(&path)
                    .preview_formatters(Path::new(&path), &commits)
            }
        });
        cx.spawn(async move |this, cx| {
            let plan = task.await;
            let _ = this.update(cx, |this, cx| {
                match plan {
                    Ok(plan) => this.plan = Some(plan),
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        let trap = Trap::new(cx);
        trap.focus(window, cx);
        Formatters {
            owner: app(window, cx),
            path,
            plan: None,
            running: None,
            report: None,
            error: None,
            scroll: ScrollHandle::new(),
            trap,
        }
    })
    .into()
}

impl Formatters {
    fn cancel(&self) {
        if let Some(flag) = &self.running {
            flag.store(true, Ordering::Release);
        }
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        if self.running.is_some() || self.report.is_some() || self.error.is_some() {
            return;
        }
        let Some(plan) = self.plan.clone() else {
            return;
        };
        let model = self.owner.clone();
        if model.read(cx).repo_path().as_ref() != Some(&self.path) {
            self.error = Some("The active repository changed. Reopen Run formatters.".into());
            cx.notify();
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.running = Some(cancel.clone());
        let (send, receive) = mpsc::sync_channel(1);
        let task = model.update(cx, |m, cx| {
            m.mutate(cx, move |backend, path| {
                let report = backend.run_formatters(path, &plan, &cancel)?;
                let outcome = report.outcome.clone();
                let _ = send.send(report);
                Ok(outcome)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.running = None;
                this.scroll.set_offset(Default::default());
                match result {
                    Ok(_) => this.report = receive.try_recv().ok(),
                    Err(e) => this.error = Some(e.message),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

impl Render for Formatters {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let mut bar = dialog::heading("Run formatters", cx);
        let mut body = v_flex()
            .flex_shrink_0()
            .gap(px(10.))
            .p(px(16.))
            .text_size(px(TEXT_S));
        if let Some(error) = &self.error {
            body = body.child(div().text_color(t.danger).child(wrapped(error.clone())));
        } else if let Some(result) = &self.report {
            body = body.child(wrapped(result.outcome.summary.clone())).child(
                div().text_color(t.text2).child(wrapped(format!(
                    "{} updated.{}",
                    counted(result.changed_versions, "file version"),
                    if result.failed_versions == 0 {
                        ""
                    } else {
                        " Failed versions kept their original contents."
                    }
                ))),
            );
            for (i, error) in result.failures.iter().enumerate() {
                body = body.child(
                    v_flex()
                        .gap(px(4.))
                        .border_t_1()
                        .border_color(t.border2)
                        .pt(px(8.))
                        .child(wrapped(format!("{}  ·  {}", error.path, error.tool)))
                        .child(
                            div().text_color(t.danger).child(
                                selectable(
                                    SharedString::from(format!("failure-{i}")),
                                    error.reason.clone(),
                                )
                                .wrap(),
                            ),
                        ),
                );
            }
            if result.failed_versions > result.failures.len() {
                body = body.child(format!("Showing {} failures.", result.failures.len()));
            }
            bar = bar.child(
                btn("finish-format", "Done").on_click(|_, window, cx| dialog::close(window, cx)),
            );
        } else if let Some(plan) = &self.plan {
            let selected = plan
                .commits
                .iter()
                .map(|c| &c[..12])
                .collect::<Vec<_>>()
                .join(", ");
            let scope = counted(plan.affected, "commit");
            let instruction=format!("Check {scope} including descendants. Apply successful edits in one undoable operation.");
            let warning=format!("Run these commands in {} only if you trust the tools and checkout. Undo cannot reverse external side effects.",self.path);
            body = body
                .child(wrapped(format!(
                    "{} selected  ·  {selected}",
                    counted(plan.commits.len(), "commit")
                )))
                .child(div().text_color(t.text2).child(wrapped(instruction)))
                .child(wrapped(warning));
            for (i, (name, tool)) in plan.tools.iter().enumerate() {
                let mut block = v_flex()
                    .gap(px(6.))
                    .border_t_1()
                    .border_color(t.border2)
                    .pt(px(10.))
                    .child(
                        h_flex().gap(px(8.)).child(name.clone()).child(
                            div()
                                .flex_1()
                                .text_color(t.text2)
                                .child(wrapped(tool.patterns.join(", "))),
                        ),
                    )
                    .child(
                        div().font_family(t.mono.clone()).child(
                            selectable(
                                SharedString::from(format!("command-{i}")),
                                format!("{:?}", tool.command),
                            )
                            .wrap(),
                        ),
                    );
                if let Some(ranges) = tool.ranges() {
                    block = block.child(div().text_color(t.text2).child(wrapped(format!(
                        "Changed lines  ·  {ranges:?}  ·  {} when no lines changed",
                        if tool.run_tool_if_zero_line_ranges == Some(true) {
                            "Run"
                        } else {
                            "Skip"
                        }
                    ))));
                }
                body = body.child(block);
            }
            if let Some(flag) = &self.running {
                bar = bar.child("Formatting…").child(
                    btn("stop-format", "Stop")
                        .disabled(flag.load(Ordering::Acquire))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel();
                            cx.notify();
                        })),
                );
            } else {
                bar = bar.child(
                    btn("run-format", "Run formatters")
                        .primary()
                        .tooltip("Run the displayed commands (⌘↵)")
                        .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
                );
            }
        } else {
            body = body.child("Reading jj configuration…");
        }
        let panel = dialog::panel(bar, body, &self.scroll, window, cx).on_key_down(cx.listener(
            |this, event: &gpui::KeyDownEvent, _, cx| {
                if crate::shortcuts::primary(event.keystroke.modifiers).platform
                    && event.keystroke.key == "enter"
                {
                    cx.stop_propagation();
                    this.run(cx);
                }
            },
        ));
        dialog::show(panel, &self.trap, cx)
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{install, jj_repo, press, scratch};
    use gpui::TestAppContext;

    #[gpui::test]
    fn selecting_the_command_does_not_start_the_formatter(cx: &mut TestAppContext) {
        let dir = scratch("format");
        let path = jj_repo(&dir, "work");
        let file = Path::new(&path).join("a.txt");
        std::fs::write(&file, "mixed\n").unwrap();
        std::fs::write(
            Path::new(&path).join(".jj/repo/config.toml"),
            "[fix.tools.upper]\ncommand=['tr','a-z','A-Z']\npatterns=['all()']\n",
        )
        .unwrap();
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(path.clone(), cx));
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        cx.run_until_parked();
        press(keys, "cmd-k", cx);
        cx.simulate_input(keys, "run formatters");
        press(keys, "enter", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Formatters>())
            .unwrap()
            .unwrap();
        panel.read_with(cx, |p, _| {
            assert!(p.error.is_none(), "{:?}", p.error);
            assert_eq!(p.plan.as_ref().unwrap().affected, 1);
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "mixed\n");
        press(keys, "cmd-enter", cx);
        panel.read_with(cx, |p, _| {
            assert!(p.error.is_none(), "{:?}", p.error);
            assert_eq!(p.report.as_ref().unwrap().changed_versions, 1);
        });
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "MIXED\n");
    }
}
