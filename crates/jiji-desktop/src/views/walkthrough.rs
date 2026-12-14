//! A run of the CLI's isolated Metro walkthrough. Its changes are frozen
//! in the worker's report. The viewer never reads the active tab.
mod stack;

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use gpui::{
    div, prelude::*, px, AnyView, App, Context, FontWeight, KeyDownEvent, ScrollHandle, Window,
};
use jiji_cli::DemoReport;

use super::dialog;
use crate::diff::{
    model::{Prepared, CODE_SIZE},
    view::DiffSurface,
};
use crate::theme::{theme, TEXT_HEAD, TEXT_M, TEXT_S};
use crate::ui::{btn, focus::Trap, h_flex, v_flex, wrapped, NodeExt as _};

struct Walkthrough {
    cancel: Arc<AtomicBool>,
    report: Option<Result<DemoReport, String>>,
    step: usize,
    /// Bottom (0) or top (1) in landing order. None shows the mixed edit.
    selected: Option<usize>,
    surface: gpui::Entity<DiffSurface>,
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
                view.select(Some(0), cx);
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
            selected: None,
            surface: cx.new(|cx| {
                let mut surface = DiffSurface::new(false, cx);
                surface.set_text_layout(true, CODE_SIZE, cx);
                surface
            }),
            scroll: ScrollHandle::new(),
            trap,
        }
    })
    .into()
}

impl Walkthrough {
    fn select(&mut self, pick: Option<usize>, cx: &mut Context<Self>) {
        let Some(Ok(report)) = &self.report else {
            return;
        };
        let diff = match pick {
            None if self.step == 0 => &report.original,
            None => return,
            Some(index) => &report.steps[self.step].changes[index].diff,
        };
        // Follow the actual edit through the split and the test fix.
        // Keep the other files in the same scrollable document.
        let path = if self.step == 3 && pick == Some(0) {
            "schedule.test.js"
        } else {
            "schedule.js"
        };
        let file = diff
            .files
            .iter()
            .position(|f| f.path == path)
            .unwrap_or_default();
        let prepared = Prepared::new(Arc::new(diff.clone()));
        self.selected = pick;
        self.surface.update(cx, |surface, cx| {
            surface.set_doc(&prepared, false, cx);
            surface.scroll_to_file(file, cx);
        });
        cx.notify();
    }

    fn toggle_original(&mut self, cx: &mut Context<Self>) {
        if self.step == 0 {
            self.select(self.selected.is_none().then_some(0), cx);
        }
    }

    fn step_by(&mut self, by: isize, cx: &mut Context<Self>) {
        let Some(Ok(report)) = &self.report else {
            return;
        };
        let index = self.step.saturating_add_signed(by);
        if index != self.step && index < report.steps.len() {
            self.step = index;
            self.scroll.set_offset(Default::default());
            // Focus the failing request until the fix, then the rebased tip.
            self.select(Some(usize::from(matches!(index, 1 | 4 | 5))), cx);
        }
    }
}

impl Render for Walkthrough {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let viewport = window.viewport_size();
        let width = (f32::from(viewport.width) - 72.).min(992.);
        let height = (f32::from(viewport.height) * 0.84 - 306.).clamp(238., 362.);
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
                body = body
                    .child(
                        div()
                            .id("walk-progress")
                            .status("Running the Metro walkthrough")
                            .text_size(px(TEXT_HEAD))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Publishing and landing two local branches…"),
                    )
                    .child(wrapped(
                        "Metro is adding a midnight tram and fixing the timetable. Jiji will \
                         split the work, catch an outdated test and land the stack.",
                    ))
                    .child(div().text_color(t.text2).child(wrapped(
                        "Your repositories stay untouched. You can cancel at any time.",
                    )));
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
                            // Keep Next in the same place on a one-line step.
                            .min_h(px(TEXT_M * 3.))
                            .line_height(gpui::relative(1.5))
                            .child(wrapped(step.body.clone())),
                    )
                    .child(self.stack(report, width, height, cx))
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
        let panel = dialog::panel(bar, body, &self.scroll, window, cx)
            .w(px(width))
            .on_key_down(cx.listener(|view, event: &KeyDownEvent, _, cx| {
                if event.keystroke.modifiers != Default::default() {
                    return;
                }
                match event.keystroke.key.as_str() {
                    "left" => view.step_by(-1, cx),
                    "right" => view.step_by(1, cx),
                    "up" => view.select(Some(1), cx),
                    "down" => view.select(Some(0), cx),
                    "o" if view.step == 0 => view.toggle_original(cx),
                    _ => return,
                }
                cx.stop_propagation();
            }));
        dialog::show(panel, &self.trap, cx)
    }
}
