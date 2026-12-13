//! One PR, opened from a badge, a ledger gate or the pull-request list.
use crate::app::app;
use crate::theme::{theme, TEXT_S, TEXT_XS};
use crate::ui::focus::{FocusRow, Trap};
use crate::ui::{
    btn, h_flex, icon_btn, selectable, truncated, v_flex, IconName,
};
use gpui::{
    div, prelude::*, px, AnyView, App, ClickEvent, Context, Div, FontWeight,
    ScrollHandle, SharedString, Window,
};
use jiji_forge::github::feedback::Feedback;

pub fn show(number: u64) -> impl Fn(&ClickEvent, &mut Window, &mut App) {
    move |_, window, cx| {
        cx.stop_propagation();
        app(window, cx).update(cx, |model, cx| model.open_feedback(number, cx));
    }
}

pub fn build(number: u64, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let mut panel = Panel {
            owner: app(window, cx),
            number,
            trap: Trap::new(cx),
            scroll: ScrollHandle::new(),
            detail: None,
            busy: false,
            error: None,
        };
        panel.trap.focus(window, cx);
        panel.load(cx);
        panel
    })
    .into()
}

struct Panel {
    owner: gpui::Entity<crate::app::AppModel>,
    number: u64,
    trap: Trap,
    scroll: ScrollHandle,
    detail: Option<Feedback>,
    busy: bool,
    error: Option<String>,
}

fn word(state: &str) -> String {
    match state {
        "SUCCESS" => "Passed".into(),
        "FAILURE" => "Failed".into(),
        _ => state.to_ascii_lowercase().replace('_', " "),
    }
}

fn link(id: impl Into<gpui::ElementId>, label: &str, url: &str) -> crate::ui::Btn {
    let url = url.to_owned();
    btn(id, format!("{label} ↗"))
        .small()
        .ghost()
        .tooltip(url.clone())
        .on_click(move |_, _, cx| crate::open_url(cx, &url))
}

impl Panel {
    fn load(&mut self, cx: &mut Context<Self>) {
        let app = self.owner.clone();
        let Some(path) = app.read(cx).repo_path() else {
            return;
        };
        self.busy = true;
        self.error = None;
        cx.notify();
        let number = self.number;
        let read = app
            .read(cx)
            .bg(cx, move |host| host.feedback(&path, number));
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(mut detail) => {
                        detail.checks.sort_by_key(|c| {
                            matches!(c.state.as_str(), "SUCCESS" | "NEUTRAL" | "SKIPPED")
                        });
                        this.detail = Some(detail);
                    }
                    Err(error) => this.error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn body(&self, detail: &Feedback, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let t = theme(cx);
        let heading = |name: &str, n: usize| {
            div()
                .text_size(px(TEXT_S))
                .font_weight(FontWeight::SEMIBOLD)
                .child(format!("{name}  {n}"))
        };
        let row = || {
            v_flex()
                .flex_shrink_0()
                .py(px(7.))
                .gap(px(4.))
                .border_b_1()
                .border_color(t.border2)
        };
        let mut body = v_flex().flex_shrink_0().gap(px(6.)).text_size(px(TEXT_S));
        if detail.partial {
            body = body.child(
                div()
                    .text_color(t.warn)
                    .child("Some results are omitted. Open GitHub to see everything."),
            );
        }
        if detail.checks.is_empty() {
            body = body.child(div().text_color(t.text3).child("No checks reported"));
        } else {
            body = body.child(heading("Checks", detail.checks.len()));
        }
        for (i, check) in detail.checks.iter().enumerate() {
            let color = match check.state.as_str() {
                "SUCCESS" => t.ok,
                "NEUTRAL" | "SKIPPED" => t.text3,
                "FAILURE" | "ERROR" | "TIMED_OUT" | "ACTION_REQUIRED" | "CANCELLED"
                | "STARTUP_FAILURE" => t.danger,
                _ => t.warn,
            };
            let line = h_flex()
                .gap(px(10.))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .child(truncated(check.name.clone())),
                )
                .child(div().text_color(color).child(word(&check.state)))
                .when_some(check.url.as_ref(), |el, url| {
                    el.child(link(("job", i), "Details", url))
                });
            let mut entry = row()
                .child(line)
                .when_some(check.description.clone(), |el, text| {
                    el.child(div().text_color(t.text2).child(text))
                });
            for (j, a) in check.annotations.iter().enumerate() {
                let id = SharedString::from(format!("annotation-{i}-{j}"));
                entry = entry
                    .child(
                        div()
                            .font_family(t.mono.clone())
                            .text_size(px(TEXT_XS))
                            .text_color(t.text2)
                            .child(truncated(format!("{}:{}", a.path, a.line))),
                    )
                    .child(selectable(id, a.message.clone()).wrap());
            }
            let key = ("check", i);
            body = body.child(FocusRow::new(key, window, cx).row(
                entry.id(key),
                &self.scroll,
                window,
                cx,
            ));
        }
        body
    }
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let mut title = format!("#{}", self.number);
        let mut content = v_flex().gap(px(10.)).p(px(16.)).flex_shrink_0();
        if let Some(error) = &self.error {
            content = content.child(div().text_color(t.danger).child(error.clone()));
        }
        if let Some(detail) = &self.detail {
            title.push_str(&format!("  {}", detail.title));
            content = content.child(self.body(detail, window, cx));
        } else if self.busy {
            content = content.child("Reading checks…");
        }
        let bar = super::dialog::heading(title, cx)
            .when_some(self.detail.as_ref(), |bar, detail| {
                bar.child(link("open-pr", "GitHub", &detail.url))
            })
            .child(
                icon_btn("reload", IconName::Refresh)
                    .tooltip("Refresh checks")
                    .disabled(self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            );
        let panel = super::dialog::panel(bar, content, &self.scroll, window, cx)
            .aria_label(format!("Checks for #{}", self.number));
        super::dialog::show(panel, &self.trap, cx)
    }
}

#[cfg(test)]
mod tests {
    use crate::app::Overlay;
    use crate::shell::Shell;
    use crate::testing::{forge::Fixture, install_mock_over, press, scratch};
    use gpui::TestAppContext;

    #[gpui::test]
    fn opening_feedback_reads_just_one_pr_and_escape_gives_focus_back(cx: &mut TestAppContext) {
        let dir = scratch("pr-feedback");
        let fixture = Fixture::mock_stack();
        let (model, repo) = install_mock_over(&dir, fixture.boxed(), cx);
        let window = cx.add_window(Shell::new);
        model.update(cx, |model, cx| model.open_repo_at(repo, cx));
        cx.run_until_parked();
        let focused =
            |cx: &mut TestAppContext| window.update(cx, |_, w, cx| w.focused(cx)).unwrap();
        let before = focused(cx);
        model.update(cx, |model, cx| model.open_feedback(42, cx));
        cx.run_until_parked();
        assert_ne!(focused(cx), before);
        model.read_with(cx, |model, _| {
            assert_eq!(model.overlay, Some(Overlay::Feedback(42)))
        });
        press(window.into(), "tab escape", cx);
        model.read_with(cx, |model, _| assert_eq!(model.overlay, None));
        assert_eq!(focused(cx), before);
        assert!(fixture.take_asked().is_empty());
    }
}
