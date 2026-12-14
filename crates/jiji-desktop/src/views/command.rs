//! A separate, explicit Run step for the installed jj. Palette navigation
//! and help searches never launch a process on their own.
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use gpui::{
    div, prelude::*, px, AnyView, App, ClipboardItem, Context, Entity, ScrollHandle, Window,
};
use jiji_core::process::jj_args;

use super::dialog;
use crate::app::app;
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::focus::Trap;
use crate::ui::{
    btn, h_flex, input::field, selectable, truncated, v_flex, wrapped, InputEvent, TextInput,
};

struct Runner {
    owner: gpui::Entity<crate::app::AppModel>,
    path: String,
    expected: String,
    input: Entity<TextInput>,
    trap: Trap,
    scroll: ScrollHandle,
    active: Option<Arc<AtomicBool>>,
    status: Option<(bool, String)>,
    output: String,
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.cancel();
    }
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Runner>| {
        let model = app(window, cx);
        let seed = model.update(cx, |m, _| std::mem::take(&mut m.command_seed));
        let input = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("jj arguments")
                .placeholder("log -r '::@'")
                .with_text(seed)
        });
        input.update(cx, |input, cx| input.focus(window, cx));
        cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            InputEvent::Submit => this.run(cx),
            InputEvent::Cancel => dialog::dismiss(&this.owner, cx),
            InputEvent::Change => {
                this.status = None;
                this.output.clear();
                cx.notify();
            }
            _ => {}
        })
        .detach();
        let model = model.read(cx);
        let snapshot = model.snapshot();
        Runner {
            owner: app(window, cx),
            path: model.repo_path().unwrap_or_default(),
            expected: snapshot
                .and_then(|s| s.operations.first())
                .map(|op| op.id.clone())
                .unwrap_or_default(),
            input,
            trap: Trap::new(cx),
            scroll: ScrollHandle::new(),
            active: None,
            status: None,
            output: String::new(),
        }
    })
    .into()
}

impl Runner {
    fn cancel(&self) {
        if let Some(cancel) = &self.active {
            cancel.store(true, Ordering::Release);
        }
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        let line = self.input.read(cx).text().to_owned();
        if let Err(message) = jj_args(&line) {
            self.status = Some((false, message));
            cx.notify();
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        self.active = Some(cancel.clone());
        self.status = None;
        self.output.clear();
        self.scroll.set_offset(Default::default());
        self.input.update(cx, |f, cx| f.set_disabled(true, cx));
        let model = self.owner.clone();
        let path = self.path.clone();
        let expected = self.expected.clone();
        let task = model.read(cx).bg(cx, move |host| {
            let result = host.run_jj(&path, &expected, &line, &cancel);
            let next = host
                .snapshot_for(&path)
                .and_then(|s| s.operations.first().map(|op| op.id.clone()));
            (result, next)
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let (result, next) = task.await;
            let _ = this.update(cx, |this, cx| {
                this.active = None;
                if let Some(next) = next {
                    this.expected = next;
                }
                this.input
                    .update(cx, |input, cx| input.set_disabled(false, cx));
                this.status = Some(match result {
                    Err(e) => (false, e.message),
                    Ok(result) => {
                        let output = result.output;
                        this.output = output.text();
                        let mut status = output.stopped.map_or_else(
                            || {
                                output.status.code().map_or_else(
                                    || output.status.to_string(),
                                    |code| format!("Exit {code}"),
                                )
                            },
                            str::to_owned,
                        );
                        let ok = output.success() && result.refresh_error.is_none();
                        if let Some(err) = result.refresh_error {
                            status.push_str(&format!(" · Refresh failed · {err}"));
                        }
                        (ok, status)
                    }
                });
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Runner {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let busy = self.active.is_some();
        let mut bar = dialog::heading("Run jj", cx);
        if !self.output.is_empty() {
            bar = bar.child(btn("copy-command-output", "Copy output").small().on_click(
                cx.listener(|this, _, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(this.output.clone()))
                }),
            ));
        }
        let mut body = v_flex()
            .flex_shrink_0()
            .p(px(14.))
            .gap(px(10.))
            .text_size(px(TEXT_S))
            .child(
                div()
                    .font_family(t.mono.clone())
                    .text_color(t.text2)
                    .child(truncated(self.path.clone())),
            )
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(div().font_family(t.mono.clone()).child("jj"))
                    .child(
                        field(&self.input, window, cx)
                            .flex_1()
                            .font_family(t.mono.clone()),
                    )
                    .child(if busy {
                        btn("stop-command", "Stop").on_click(cx.listener(|this, _, _, cx| {
                            this.cancel();
                            cx.notify();
                        }))
                    } else {
                        btn("run-command", "Run")
                            .primary()
                            .disabled(self.input.read(cx).is_empty())
                            .on_click(cx.listener(|this, _, _, cx| this.run(cx)))
                    }),
            );
        if let Some((ok, status)) = &self.status {
            body = body.child(
                div()
                    .text_color(if *ok { t.text2 } else { t.danger })
                    .child(wrapped(status.clone())),
            );
        } else if busy {
            body =
                body.child(div().text_color(t.text2).child(
                    "Running… Closing stops the process. Changes already made will remain.",
                ));
        } else {
            let hint = "Return runs the installed jj in this folder. Commands and aliases \
                        may change files, run tools or contact remotes. Use a terminal for \
                        interactive commands.";
            body = body.child(
                div()
                    .text_size(px(TEXT_XS))
                    .text_color(t.text2)
                    .child(wrapped(hint)),
            );
        }
        if !self.output.is_empty() {
            let mut out = v_flex().p(px(9.)).bg(t.bg2).font_family(t.mono.clone());
            let mut rest = self.output.as_str();
            let mut n = 0;
            while !rest.is_empty() {
                let end = rest.floor_char_boundary(4096);
                let split = if end == rest.len() {
                    end
                } else {
                    rest[..end].rfind('\n').map_or(end, |i| i + 1)
                };
                let (part, tail) = rest.split_at(split);
                out = out.child(
                    selectable(("jj-output", n), part.trim_end_matches('\n').to_owned()).wrap(),
                );
                rest = tail;
                n += 1usize;
            }
            body = body.child(out);
        }
        dialog::show(
            dialog::panel(bar, body, &self.scroll, window, cx),
            &self.trap,
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::Overlay;
    use crate::shell::Shell;
    use crate::testing::{install, jj_repo, press, scratch};
    use gpui::TestAppContext;

    #[gpui::test]
    fn a_palette_command_is_only_a_preview_and_an_old_operation_is_refused(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("run-jj");
        let path = jj_repo(&dir, "repo");
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(path.clone(), cx));
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        cx.run_until_parked();
        let head = |cx: &mut TestAppContext| {
            model.read_with(cx, |m, _| m.snapshot().unwrap().operations[0].id.clone())
        };
        let original = head(cx);
        press(keys, "cmd-k", cx);
        cx.simulate_input(keys, "jj describe -m 'two words'");
        press(keys, "enter", cx);
        assert_eq!(
            model.read_with(cx, |m, _| m.overlay),
            Some(Overlay::Command)
        );
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Runner>())
            .unwrap()
            .unwrap();
        panel.read_with(cx, |p, cx| {
            assert_eq!(p.path, path);
            assert_eq!(p.input.read(cx).text(), "describe -m 'two words'");
            assert!(p.active.is_none() && p.status.is_none());
        });
        assert_eq!(head(cx), original);
        panel.update(cx, |p, cx| {
            p.expected = "a stale id".into();
            p.run(cx);
        });
        cx.run_until_parked();
        panel.read_with(cx, |p, _| {
            let (success, text) = p.status.as_ref().unwrap();
            assert!(!success && text.contains("Repository changed"), "{text}");
        });
        assert_eq!(original, head(cx));
    }
}
