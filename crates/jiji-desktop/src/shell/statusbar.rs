//! The status line: what just happened (with the way back one click
//! away), what a drag would do, or the repo's latest operation — plus the
//! activity chips that stay visible from every section.

use gpui::{div, prelude::*, px, Context, FontWeight, Role};

use super::Shell;
use crate::app::Section;
use crate::logic::autoland::{self, ChipTone};
use crate::logic::inspect::Tone;
use crate::logic::palette::cli_notice;
use crate::logic::text::{abbreviate_hashes, short_id};
use crate::theme::{theme, Theme, RADIUS_S, STATUSBAR_H, TEXT_XS};
use crate::ui::{
    dot, h_flex, icon, kbd, tooltip, IconName, NodeExt as _, Tabbable as _, Tabular as _,
};

impl Shell {
    pub(super) fn render_statusbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let model = self.app.read(cx);
        let snapshot = model.snapshot().cloned();
        let ui = model.ui();
        let quiet_dot = Theme::fade(t.text3, 0.7);
        let msg = |text: String| div().min_w_0().truncate().text_color(t.text2).child(text);
        let dismiss = |id: &'static str, name: &'static str| {
            div()
                .id(id)
                .debug_selector(move || id.into())
                .role(Role::Button)
                .aria_label(name)
                .tabbable_in(t.accent)
                .flex()
                .flex_shrink_0()
                .items_center()
                .justify_center()
                .size(px(16.))
                .rounded(px(RADIUS_S))
                .cursor_pointer()
                .hover(|style| style.bg(t.bg_hover))
                .child(icon(IconName::Close, 10., t.text3))
        };

        let mut bar = h_flex()
            .w_full()
            .h(px(STATUSBAR_H))
            .flex_shrink_0()
            .gap(px(8.))
            .px(px(12.))
            .border_t_1()
            .border_color(t.border2)
            .text_size(px(TEXT_XS))
            .text_color(t.text3);

        let connection = snapshot
            .as_ref()
            .and_then(|s| model.host.remote.get(&s.repo_path));
        if let Some(reason) = connection.as_ref().and_then(|c| c.error()) {
            let message = ui
                .error
                .as_ref()
                .map(|e| e.message.clone())
                .unwrap_or(reason);
            bar = bar.child(dot(t.warn, 6.)).child(
                div()
                    .id("ssh-error")
                    .alert(message.clone())
                    .min_w_0()
                    .truncate()
                    .text_color(t.warn)
                    .tooltip(tooltip(message.clone()))
                    .child(message),
            );
        } else if let Some(hint) = &model.drag_hint {
            // The live meaning of the drag gesture, mirroring the plan card.
            bar = match hint.allowed {
                Some(true) => bar
                    .child(dot(t.accent, 6.))
                    .child(msg(hint.text.clone())),
                Some(false) => bar.child(dot(t.danger, 6.)).child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(t.danger)
                        .child(hint.text.clone()),
                ),
                None => bar.child(dot(quiet_dot, 6.)).child(msg(hint.text.clone())),
            };
        } else if let Some(error) = &ui.error {
            // Errors hold the line until the next snapshot or a dismissal;
            // the full text (jj's multi-line hints included) reads on hover.
            let app = self.app.clone();
            bar = bar
                .child(dot(t.danger, 6.))
                .child(
                    div()
                        .id("status-error")
                        .debug_selector(|| "status-error".into())
                        .alert(error.message.clone())
                        .min_w_0()
                        .truncate()
                        .text_color(t.danger)
                        .tooltip(tooltip(error.message.clone()))
                        .child(error.message.lines().next().unwrap_or_default().to_owned()),
                )
                .when_some(
                    error.workspace.as_ref().and_then(|name| {
                        snapshot
                            .as_ref()?
                            .workspaces
                            .iter()
                            .find(|w| !w.is_current && w.name == *name)?
                            .path
                            .clone()
                    }),
                    |bar, path| {
                        bar.child(
                            div()
                                .id("undo-switch")
                                .debug_selector(|| "undo-switch".into())
                                .aria_label("Switch workspace")
                                .role(Role::Button)
                                .tabbable_in(t.accent)
                                .flex_shrink_0()
                                .cursor_pointer()
                                .text_color(t.accent_strong)
                                .hover(|el| el.underline())
                                .tooltip(tooltip(format!("Open {path} without undoing anything")))
                                .child("Switch workspace")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.app.update(cx, |model, cx| {
                                        model.dismiss_error(cx);
                                        model.open_workspace(&path, cx);
                                    });
                                })),
                        )
                    },
                )
                .child(
                    dismiss("error-dismiss", "Dismiss error")
                        .tooltip(tooltip("Dismiss"))
                        .on_click(move |_, _, cx| app.update(cx, |m, cx| m.dismiss_error(cx))),
                );
        } else if let Some(crumb) = &ui.last_mutation {
            // A just-run mutation takes the line for a few seconds, with
            // the way back one click away.
            let app = self.app.clone();
            let op_id = crumb.outcome.operation_id.clone();
            let mut link = h_flex()
                .id("breadcrumb")
                .role(Role::Button)
                .aria_label(crumb.outcome.summary.clone())
                .aria_description("Show in Operations")
                .tabbable_in(t.accent)
                .gap(px(8.))
                .min_w_0()
                .text_color(t.text1)
                .cursor_pointer()
                .hover(|style| style.text_color(t.accent_strong))
                .tooltip(tooltip("Show in Operations"))
                .on_mouse_down(gpui::MouseButton::Right, |event, window, cx| {
                    cx.stop_propagation();
                    crate::app::app(window, cx).update(cx, |model, cx| {
                        model.open_breadcrumb_menu(event.position, cx)
                    });
                })
                .on_click(move |_, _, cx| {
                    app.update(cx, |m, cx| {
                        m.dismiss_breadcrumb(cx);
                        m.go_to_section(Section::Operations, cx);
                    })
                })
                .child(div().truncate().child(crumb.outcome.summary.clone()));
            if let Some(op) = &op_id {
                link = link.child(
                    div()
                        .flex_shrink_0()
                        .font_family(t.mono.clone())
                        .text_color(t.text3)
                        .child(short_id(op, 8).to_owned()),
                );
            }
            // What just happened is read out once, as it lands.
            let mut line = h_flex()
                .id("breadcrumb-line")
                .status(crumb.outcome.summary.clone())
                .gap(px(8.))
                .min_w_0()
                .child(dot(t.accent, 6.))
                .child(link);
            if op_id.is_some() {
                let undoing = self.undoing;
                let mut undo = h_flex()
                    .id("breadcrumb-undo")
                    .role(Role::Button)
                    .aria_label(if undoing { "Undoing" } else { "Undo" })
                    .flex_shrink_0()
                    .gap(px(4.))
                    .h(px(18.))
                    .px(px(6.))
                    .rounded(px(RADIUS_S))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(t.accent_strong)
                    .child(icon(IconName::Undo, 11., t.accent_strong))
                    .child(if undoing { "Undoing…" } else { "Undo" });
                undo = if undoing {
                    undo.opacity(0.6)
                } else {
                    undo.tabbable_in(t.accent)
                        .aria_description("Revert this operation")
                        .cursor_pointer()
                        .hover(|style| style.bg(t.accent_dim))
                        .tooltip(tooltip("Revert this operation"))
                        .on_click(cx.listener(|this, _, _, cx| this.undo(cx)))
                };
                line = line.child(undo);
            }
            bar = bar.child(line);
        } else if let Some(notice) = model
            .cli
            .status
            .as_ref()
            .filter(|_| model.cli.notice)
            .and_then(|status| Some((status.path.clone()?, cli_notice(status)?)))
            .map(|(path, notice)| format!("Installed at {path}. {notice}"))
        {
            // The palette installed the launcher and closed; another
            // `jiji` may be the one a terminal runs. Said once, until
            // dismissed; the whole of it reads on hover.
            let app = self.app.clone();
            bar = bar
                .child(dot(t.warn, 6.))
                .child(
                    div()
                        .id("cli-notice")
                        .debug_selector(|| "cli-notice".into())
                        .status(notice.clone())
                        .min_w_0()
                        .truncate()
                        .text_color(t.text2)
                        .tooltip(tooltip(notice.clone()))
                        .child(notice),
                )
                .child(
                    dismiss("cli-notice-dismiss", "Dismiss")
                        .tooltip(tooltip("Dismiss"))
                        .on_click(move |_, _, cx| app.update(cx, |m, cx| m.dismiss_cli_notice(cx))),
                );
        } else if model.crashed {
            // The panic that ended the last session is in the log; the tabs
            // it had open are back.
            let app = self.app.clone();
            bar = bar
                .child(dot(t.warn, 6.))
                .child(
                    div()
                        .id("crash-notice")
                        .status("The last session ended unexpectedly.")
                        .min_w_0()
                        .child(msg("The last session ended unexpectedly.".into())),
                )
                .child(
                    div()
                        .id("crash-log")
                        .role(Role::Button)
                        .aria_label("Show Log")
                        .tabbable_in(t.accent)
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .h(px(18.))
                        .px(px(6.))
                        .rounded(px(RADIUS_S))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.accent_strong)
                        .cursor_pointer()
                        .hover(|style| style.bg(t.accent_dim))
                        .tooltip(tooltip("Open the log, where the error was recorded"))
                        .on_click(|_, _, cx| {
                            if crate::headless::allow_launch().is_ok() {
                                cx.open_with_system(&crate::diagnostics::log_path());
                            }
                        })
                        .child("Show Log"),
                )
                .child(
                    dismiss("crash-dismiss", "Dismiss")
                        .tooltip(tooltip("Dismiss"))
                        .on_click(move |_, _, cx| {
                            app.update(cx, |m, cx| m.dismiss_crash_notice(cx))
                        }),
                );
        } else if snapshot
            .as_ref()
            .is_some_and(|s| model.is_demo(&s.repo_path))
        {
            let app = self.app.clone();
            bar = bar
                .child(dot(t.accent, 6.))
                .child(msg("Metro demo edits last until this window closes.".into()))
                .child(
                    crate::ui::btn("demo-walk", "Walk through landing a stack")
                        .icon(IconName::Publish)
                        .small()
                        .ghost()
                        .tooltip("Open the offline walkthrough in a separate temporary repository")
                        .on_click(move |_, _, cx| app.update(cx, |m, cx| m.show_walkthrough(cx))),
                );
        } else if let Some(op) = snapshot.as_ref().and_then(|s| {
            // Every look at the repo snapshots the working copy, so the
            // newest operation is nearly always that; the line names the
            // newest one that did something.
            s.operations
                .iter()
                .find(|op| !op.is_snapshot)
                .or(s.operations.first())
        }) {
            // The operation's station, in its family's hue as the journal
            // draws it.
            let hue = crate::views::operations::op_hue(
                crate::logic::ops::op_kind(&op.description, op.is_snapshot),
                &t,
            );
            bar = bar
                .child(crate::ui::node_mark(
                    crate::ui::Mark::Station { filled: false },
                    hue,
                    8.,
                ))
                .child(msg(abbreviate_hashes(&op.description)))
                .child(
                    div()
                        .id("status-op-age")
                        .flex_shrink_0()
                        .tabular()
                        .tooltip(tooltip(crate::ui::absolute_time(&op.timestamp)))
                        .child(crate::ui::from_now(&op.timestamp)),
                );
            if snapshot.as_ref().is_some_and(|s| s.backend == "mock") {
                bar = bar.child(div().flex_shrink_0().text_color(t.warn).child("mock data"));
            }
        } else if snapshot.is_some() || model.tab().opening.is_some() {
            let text = if snapshot.is_some() {
                "No operations yet"
            } else {
                "Opening repository…"
            };
            bar = bar.child(dot(quiet_dot, 6.)).child(msg(text.into()));
        } else {
            // The empty tab already shows Open and Search. Keep the
            // shortcuts for managing tabs on the window's status line.
            let shortcut = |id: &'static str, keys: &'static str, title: &'static str| {
                let keys = crate::shortcuts::display(cx, keys);
                h_flex()
                    .id(id)
                    .role(Role::Button)
                    .aria_label(title)
                    .aria_keyshortcuts(keys.clone())
                    .tabbable_in(t.accent)
                    .cursor_pointer()
                    .rounded(px(RADIUS_S))
                    .h(px(22.))
                    .px(px(4.))
                    .gap(px(5.))
                    .hover(|style| style.bg(t.bg_hover).text_color(t.text1))
                    .child(kbd(keys, cx))
                    .child(title)
            };
            let app = self.app.clone();
            bar = bar.child(
                shortcut("status-new-tab", "⌘T", "New tab")
                    .on_click(move |_, _, cx| app.update(cx, |m, cx| m.new_tab(cx))),
            );
            if let Some(name) = model.reopenable_tab() {
                let app = self.app.clone();
                bar = bar.child(
                    shortcut("status-reopen-tab", "⌘⇧T", "Reopen closed tab")
                        .tooltip(tooltip(format!("Reopen {name}")))
                        .on_click(move |_, _, cx| app.update(cx, |m, cx| m.reopen_closed_tab(cx))),
                );
            }
        }

        bar = bar.child(div().flex_1());
        if let Some(connection) = connection {
            let reconnect = connection.error().is_some();
            let action = if ui.remote_busy {
                "Working…"
            } else if reconnect {
                "Reconnect"
            } else {
                "Disconnect"
            };
            let host = &connection.endpoint().host;
            let platform = connection.platform();
            let app = self.app.clone();
            bar = bar.child(
                h_flex()
                    .id("ssh-status")
                    .debug_selector(|| "ssh-status".into())
                    .role(Role::Button)
                    .aria_label(format!("{action} {host} over SSH"))
                    .tabbable_in(t.accent)
                    .gap(px(6.))
                    .max_w(px(360.))
                    .px(px(6.))
                    .cursor_pointer()
                    .hover(|s| s.bg(t.bg_hover))
                    .child(dot(if reconnect { t.warn } else { t.accent }, 6.))
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(format!("SSH · {host} · {platform}")),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_color(t.accent_strong)
                            .child(action),
                    )
                    .on_click(move |_, _, cx| {
                        app.update(cx, |m, cx| m.change_connection(reconnect, cx))
                    }),
            );
        }

        // The activity chips: every auto-land job story stays visible from
        // every section (the live job first), and clicking one lands on
        // the Publish job cards.
        let repo_path = snapshot.as_ref().map(|s| s.repo_path.as_str());
        for (ix, status) in autoland::visible_jobs(&model.autoland.jobs, repo_path)
            .into_iter()
            .enumerate()
        {
            let chip = autoland::chip(status);
            let color = match chip.tone {
                ChipTone::Accent => t.accent_strong,
                ChipTone::Tone(Tone::Ok) => t.ok,
                ChipTone::Tone(Tone::Warn) => t.warn,
                ChipTone::Tone(Tone::Danger) => t.danger,
                ChipTone::Tone(Tone::Muted) => t.text3,
            };
            let label = if model.autoland.stopping && status.live {
                format!("Auto-land {}: stopping…", status.record.state.head_bookmark)
            } else {
                chip.label
            };
            let app = self.app.clone();
            let mut wrap = h_flex().flex_shrink_0().gap(px(2.)).child(
                h_flex()
                    .id(("autoland-chip", ix))
                    .role(Role::Button)
                    .aria_label(label.clone())
                    .aria_description(autoland::story(status))
                    .tabbable_in(t.accent)
                    .gap(px(5.))
                    .h(px(18.))
                    .px(px(6.))
                    .max_w(px(280.))
                    .rounded(px(RADIUS_S))
                    .text_color(color)
                    .cursor_pointer()
                    .hover(|style| style.bg(t.bg_hover))
                    .tooltip(tooltip(autoland::story(status)))
                    .on_click(move |_, _, cx| {
                        app.update(cx, |m, cx| m.go_to_section(Section::Publish, cx))
                    })
                    // A job at work keeps a slow heartbeat.
                    .child(if chip.pulse {
                        crate::ui::motion::pulse_dot(color, 6.).into_any_element()
                    } else {
                        dot(color, 6.).into_any_element()
                    })
                    .child(div().truncate().child(label)),
            );
            if chip.dismissable {
                let app = self.app.clone();
                let status = status.clone();
                wrap = wrap.child(
                    dismiss("autoland-dismiss", "Dismiss")
                        .id(("autoland-dismiss", ix))
                        .tooltip(tooltip("Dismiss"))
                        .on_click(move |_, _, cx| {
                            app.update(cx, |m, cx| m.dismiss_autoland(&status, cx))
                        }),
                );
            }
            bar = bar.child(wrap);
        }

        if let Some(version) = &model.update.read(cx).version {
            // A downloaded update waits for the user; nothing restarts on
            // its own.
            let installing = model.update.read(cx).installing;
            let app = self.app.clone();
            let mut el = h_flex()
                .id("app-update")
                .role(Role::Button)
                .aria_label(if installing {
                    "Updating".to_owned()
                } else {
                    format!("Restart to update to {version}")
                })
                .flex_shrink_0()
                .gap(px(4.))
                .h(px(18.))
                .px(px(6.))
                .rounded(px(RADIUS_S))
                .font_weight(FontWeight::MEDIUM)
                .text_color(t.accent_strong)
                .child(icon(IconName::ArrowUp, 11., t.accent_strong))
                .child(if installing {
                    "Updating…".to_owned()
                } else {
                    format!("Restart to update to {version}")
                });
            if !installing {
                el = el
                    .tabbable_in(t.accent)
                    .cursor_pointer()
                    .hover(|style| style.bg(t.accent_dim))
                    .tooltip(tooltip(format!(
                        "Jiji {version} is downloaded. Restart to install it."
                    )))
                    .on_click(move |_, _, cx| app.update(cx, |m, cx| m.restart_to_update(cx)));
            }
            bar = bar.child(el);
        }

        // The backend names itself only when it is not the usual one.
        if let Some(snapshot) = snapshot
            .as_ref()
            .filter(|s| !matches!(s.backend.as_str(), "jj-lib" | "ssh"))
        {
            bar = bar.child(
                div()
                    .id("backend")
                    .flex_shrink_0()
                    .font_family(t.mono.clone())
                    .tooltip(tooltip("Repository backend"))
                    .child(snapshot.backend.clone()),
            );
        }
        bar
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext};

    use crate::shell::Shell;

    #[gpui::test]
    fn refused_undo_offers_the_origin_without_retrying_it(cx: &mut TestAppContext) {
        use jiji_core::{JjBackend, RepoBackend as _};
        let dir = crate::testing::scratch("undo-switch");
        let repo = crate::testing::jj_repo(&dir, "main");
        let sibling = dir.join("second");
        let jj = JjBackend::default();
        jj.add_workspace(repo.as_ref(), "second", &sibling, None)
            .unwrap();
        let wc = jj.open(&sibling).unwrap().working_copy;
        jj.describe(&sibling, &wc, "keep this").unwrap();
        let before = jj.open(&sibling).unwrap().operations[0].id.clone();
        let model = crate::testing::install(&dir, cx);
        model.update(cx, |model, cx| model.open_repo_at(repo, cx));
        let window = cx.add_window(Shell::new);
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.simulate_keystrokes("cmd-z");
        cx.run_until_parked();
        let button = cx.debug_bounds("undo-switch").unwrap().center();
        cx.simulate_click(button, Modifiers::none());
        cx.run_until_parked();
        model.read_with(&cx, |m, _| {
            assert_eq!(m.repo_path().as_deref(), sibling.to_str());
            assert_eq!(m.snapshot().unwrap().operations[0].id, before);
        });
    }

    #[gpui::test]
    fn an_error_shows_its_first_line_reads_whole_on_hover_and_is_dismissed(
        cx: &mut TestAppContext,
    ) {
        let dir = crate::testing::scratch("status-error");
        let (model, repo) = crate::testing::install_mock(&dir, cx);
        let snapshot = jiji_core::mock::mock_snapshot(std::path::Path::new(&repo));
        model.update(cx, |model, cx| model.plant_repo(snapshot, cx));
        let window = cx.add_window(Shell::new);
        let message = "Error: Revision `zzz` doesn't exist\nHint: Did you mean `zzzz`?";
        model.update(cx, |model, cx| model.set_error(message, cx));
        let mut cx = VisualTestContext::from_window(window.into(), cx);
        cx.run_until_parked();
        let line = cx
            .debug_bounds("status-error")
            .expect("the error holds the line");
        cx.simulate_mouse_move(line.center(), None, Modifiers::none());
        cx.executor()
            .advance_clock(crate::ui::tooltip::SHOW_DELAY * 2);
        cx.run_until_parked();
        let shown = cx.update(|_, cx| crate::ui::tooltip::showing(cx));
        assert_eq!(shown.as_deref(), Some(message));
        let dismiss = cx
            .debug_bounds("error-dismiss")
            .expect("it can be dismissed");
        cx.simulate_click(dismiss.center(), Modifiers::none());
        cx.run_until_parked();
        model.read_with(&cx, |model, _| assert_eq!(model.ui().error, None));
        assert!(cx.debug_bounds("status-error").is_none());
    }
}
