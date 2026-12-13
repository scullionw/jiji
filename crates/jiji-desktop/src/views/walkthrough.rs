//! A run of the CLI's isolated Metro walkthrough. The only state this
//! view owns is the job and its report. No edits touch the active tab.
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use gpui::{div, prelude::*, px, AnyView, App, Context, FontWeight, KeyDownEvent, ScrollHandle, Window};
use jiji_cli::DemoReport;

use super::dialog;
use crate::theme::{theme, TEXT_HEAD, TEXT_M, TEXT_S};
use crate::ui::{btn, focus::Trap, h_flex, v_flex, wrapped, NodeExt as _};

struct Walkthrough {
    cancel: Arc<AtomicBool>,
    report: Option<Result<DemoReport, String>>,
    step: usize,
    scroll: ScrollHandle,
    trap: Trap,
}

impl Drop for Walkthrough {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
    }
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Walkthrough>| {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let task = cx.background_spawn(async move { jiji_cli::stack_demo(&flag) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |view, cx| {
                view.report = Some(result);
                cx.notify();
            });
        })
        .detach();
        let trap = Trap::new(cx);
        trap.focus(window, cx);
        Walkthrough {
            cancel,
            report: None,
            step: 0,
            scroll: ScrollHandle::new(),
            trap,
        }
    })
    .into()
}

impl Walkthrough {
    fn step_by(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(Ok(report)) = &self.report else {
            return;
        };
        let index = self.step.saturating_add_signed(by);
        if index != self.step && index < report.steps.len() {
            self.step = index;
            self.scroll.set_offset(Default::default());
            cx.notify();
        }
    }
}

impl Render for Walkthrough {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let mut bar = dialog::heading("Metro   ·   Offline walkthrough", cx);
        let mut body = v_flex()
            .flex_shrink_0()
            .min_h(px(220.))
            .p(px(20.))
            .gap(px(14.))
            .text_size(px(TEXT_M));
        match &self.report {
            None => {
                bar = bar.child(
                    btn("walk-stop", "Cancel").on_click(|_, window, cx| dialog::close(window, cx)),
                );
                body=body.child(div().id("walk-progress").status("Running the Metro walkthrough")
                        .text_size(px(TEXT_HEAD)).font_weight(FontWeight::SEMIBOLD)
                        .child("Publishing and landing two local branches…"))
                    .child(wrapped("Metro is adding a midnight tram. A single change also fixes how the timetable displays minutes. Jiji will split the work, catch an outdated test and land the stack."))
                    .child(div().text_color(t.text2).child(wrapped("Your repositories stay untouched. You can cancel at any time.")));
            }
            Some(Err(message)) => {
                body = body.child(
                    div()
                        .id("walk-error")
                        .alert(message.clone())
                        .text_color(t.danger)
                        .child(wrapped(message.clone())),
                );
            }
            Some(Ok(report)) => {
                let n = report.steps.len();
                let step = &report.steps[self.step];
                let progress = format!("{} of {n}", self.step + 1);
                bar = bar
                    .child(
                        div()
                            .text_color(t.text2)
                            .text_size(px(TEXT_S))
                            .child(progress.clone()),
                    )
                    .child(
                        btn("walk-back", "Previous")
                            .disabled(self.step == 0)
                            .tooltip("Previous step (←)")
                            .on_click(cx.listener(|view, _, _, cx| view.step_by(-1, cx))),
                    );
                bar = if self.step + 1 == n {
                    bar.child(
                        btn("walk-finish", "Done")
                            .primary()
                            .on_click(|_, window, cx| dialog::close(window, cx)),
                    )
                } else {
                    bar.child(
                        btn("walk-next", "Next")
                            .primary()
                            .tooltip("Next step (→)")
                            .on_click(cx.listener(|view, _, _, cx| view.step_by(1, cx))),
                    )
                };
                let mut details = v_flex()
                    .bg(t.bg2)
                    .p(px(12.))
                    .gap(px(6.))
                    .font_family(t.mono.clone())
                    .text_size(px(TEXT_S));
                for line in &step.evidence {
                    details = details.child(wrapped(line.clone()));
                }
                body = body
                    .child(
                        div()
                            .id("walk-title")
                            .status(format!("{progress}. {}. {}", step.title, step.body))
                            .text_size(px(TEXT_HEAD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(step.title.clone()),
                    )
                    .child(
                        div()
                            .line_height(gpui::relative(1.5))
                            .child(wrapped(step.body.clone())),
                    )
                    .child(details);
            }
        }
        body = body.child(
            h_flex()
                .mt_auto()
                .pt(px(10.))
                .gap(px(12.))
                .border_t_1()
                .border_color(t.border2)
                .text_size(px(TEXT_S))
                .text_color(t.text2)
                .child(div().flex_1().child(wrapped(
                    "Temporary jj and Git repositories. Simulated pull requests and checks.",
                )))
                .child(div().font_family(t.mono.clone()).child("jiji demo")),
        );
        let panel = dialog::panel(bar, body, &self.scroll, window, cx).on_key_down(cx.listener(
            |view, event: &KeyDownEvent, _, cx| {
                if event.keystroke.modifiers != Default::default() {
                    return;
                }
                let by = match event.keystroke.key.as_str() {
                    "left" => -1,
                    "right" => 1,
                    _ => return,
                };
                cx.stop_propagation();
                view.step_by(by, cx);
            },
        ));
        dialog::show(panel, &self.trap, cx)
    }
}
