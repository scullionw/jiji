//! The Pull requests page: every open PR as a row with fetch-for-review
//! (any PR — cross-fork included — lands in a local bookmark via
//! `refs/pull/N/head`) and re-run-failed-CI, plus a by-number lookup for
//! PRs the open list cannot see.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString, Window};
use jiji_core::snapshot::RepoSnapshot;
use jiji_forge::PrSummary;

use super::PublishView;
use crate::logic::menu::{bookmark_taken, review_bookmark};
use crate::logic::pr::checks_glyph;
use crate::logic::publish::{rerun_summary, review_head, review_matches};
use crate::theme::{theme, RADIUS_L, TEXT_M, TEXT_S, TEXT_XS, TOOLBAR_H};
use crate::ui::{
    btn, h_flex, input::field, plan_panel, ref_label, scrollbar, tooltip, truncated, v_flex,
    Tabbable as _,
};

impl PublishView {
    /// The fetch-for-review panel: pick a PR (row click or number lookup),
    /// name the bookmark, confirm.
    pub(super) fn open_review_panel(
        &mut self,
        pr: PrSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = review_bookmark(pr.number);
        self.review_for = Some(pr);
        self.review_error = None;
        self.review_done = None;
        self.review_name.update(cx, |input, cx| {
            input.set_text(&name, cx);
            input.select_all_text(cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn close_review_panel(&mut self, cx: &mut Context<Self>) {
        self.review_for = None;
        self.review_error = None;
        cx.notify();
    }

    fn review_name_taken(&self, snapshot: &RepoSnapshot, cx: &gpui::App) -> bool {
        bookmark_taken(self.review_name.read(cx).text(), &snapshot.bookmarks)
    }

    pub(super) fn fetch_for_review(&mut self, cx: &mut Context<Self>) {
        let (Some(pr), Some(snapshot)) = (self.review_for.clone(), self.snapshot.clone()) else {
            return;
        };
        let remote = self
            .app
            .read(cx)
            .forge
            .status
            .as_ref()
            .and_then(|status| status.repo.as_ref())
            .map(|repo| repo.remote.clone());
        let name = self.review_name.read(cx).text().trim().to_owned();
        let Some(remote) = remote else {
            return;
        };
        if self.review_busy || name.is_empty() || self.review_name_taken(&snapshot, cx) {
            return;
        }
        self.review_busy = true;
        self.review_error = None;
        cx.notify();
        let bookmark = name.clone();
        let task = self.app.update(cx, |model, cx| {
            model.mutate(cx, move |backend, path| {
                backend.fetch_pr_head(path, &remote, pr.number, &bookmark)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.review_busy = false;
                match result {
                    Ok(outcome) => {
                        this.review_done = Some((name, outcome.target_change));
                        this.review_for = None;
                    }
                    Err(error) => this.review_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn lookup_number(&self, cx: &gpui::App) -> Option<u64> {
        let text = self.lookup.read(cx).text().trim();
        text.strip_prefix('#')
            .unwrap_or(text)
            .parse()
            .ok()
            .filter(|&n| n > 0)
    }

    /// The by-number lookup feeding the same panel.
    pub(super) fn lookup_pr(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let number = self.lookup_number(cx);
        let (Some(number), Some(repo)) = (number, self.repo_path(cx)) else {
            return;
        };
        if self.lookup_busy {
            return;
        }
        self.lookup_busy = true;
        self.lookup_error = None;
        cx.notify();
        let found = self
            .app
            .read(cx)
            .bg(cx, move |host| host.forge_pr(&repo, number));
        cx.spawn_in(window, async move |this, cx| {
            let result = found.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.lookup_busy = false;
                match result {
                    Ok(pr) => this.open_review_panel(pr, window, cx),
                    Err(error) => this.lookup_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Re-run failed CI, per row; the note under the bar tells what
    /// happened, and the badge refresh follows GitHub's answer.
    pub(super) fn rerun_ci(&mut self, number: u64, cx: &mut Context<Self>) {
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        if self.rerun_busy.is_some() {
            return;
        }
        self.rerun_busy = Some(number);
        self.rerun_note = None;
        cx.notify();
        let asked = self
            .app
            .read(cx)
            .bg(cx, move |host| host.rerun_failed_ci(&repo, number));
        cx.spawn(async move |this, cx| {
            let result = asked.await;
            let _ = this.update(cx, |this, cx| {
                this.rerun_busy = None;
                this.rerun_note = Some(match result {
                    Ok(report) => {
                        this.app.update(cx, |model, cx| model.refresh_forge_prs(cx));
                        format!("#{number}: {}", rerun_summary(&report))
                    }
                    Err(error) => format!("#{number}: {}", error.message),
                });
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn render_review_page(
        &mut self,
        snapshot: &RepoSnapshot,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let (prs, owner, prs_loading) = {
            let forge = &self.app.read(cx).forge;
            (
                forge.prs.clone(),
                forge
                    .status
                    .as_ref()
                    .and_then(|status| status.repo.as_ref())
                    .map(|repo| repo.owner.clone()),
                forge.prs_loading,
            )
        };
        let source = prs.zip(owner);
        let query = self.lookup.read(cx).text().trim().to_lowercase();
        let all = source
            .as_ref()
            .map_or(&[][..], |(prs, _)| prs.report.prs.as_slice());
        let matches = (!query.is_empty()).then(|| {
            all.iter()
                .enumerate()
                .filter_map(|(i, pr)| review_matches(pr, &query).then_some(i))
                .collect::<Vec<_>>()
        });
        let count = matches.as_ref().map_or(all.len(), Vec::len);

        let mut page = v_flex().flex_1().min_h_0().child(
            h_flex()
                .flex_shrink_0()
                .h(px(TOOLBAR_H))
                .gap(px(12.))
                .pl(px(16.))
                .pr(px(8.))
                .border_b_1()
                .border_color(t.border2)
                .child(
                    div()
                        .text_size(px(TEXT_S))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(t.text2)
                        .child(if prs_loading && source.is_none() {
                            "Finding pull requests…".to_owned()
                        } else if matches.is_some() {
                            format!("{count} of {} open", all.len())
                        } else {
                            format!(
                                "{count} open pull request{}",
                                if count == 1 { "" } else { "s" }
                            )
                        }),
                )
                .child(div().flex_1())
                .child(
                    field(&self.lookup, window, cx)
                        .w(px(362.))
                        .min_w(px(140.))
                        .h(px(26.)),
                )
                .child(
                    btn(
                        "review-lookup",
                        if self.lookup_busy {
                            "Finding…"
                        } else {
                            "Look up"
                        },
                    )
                    .disabled(self.lookup_busy || self.lookup_number(cx).is_none())
                    .on_click(cx.listener(|this, _, window, cx| this.lookup_pr(window, cx))),
                ),
        );
        let notice = |text: String, error: bool| {
            div()
                .flex_shrink_0()
                .py(px(6.))
                .px(px(16.))
                .border_b_1()
                .border_color(t.border2)
                .text_size(px(TEXT_S))
                .text_color(if error { t.danger } else { t.text2 })
                .child(text)
        };
        if let Some(error) = &self.lookup_error {
            page = page.child(notice(error.clone(), true));
        }
        if let Some(pr) = self.review_for.clone() {
            let url = pr.url.clone();
            let taken = self.review_name_taken(snapshot, cx);
            let empty = self.review_name.read(cx).text().trim().is_empty();
            let mut panel = plan_panel(cx)
                .flex_shrink_0()
                .m(px(12.))
                .rounded(px(RADIUS_L))
                .child(
                    h_flex()
                        .gap(px(8.))
                        .min_w_0()
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(TEXT_M))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(t.text1)
                                .child(format!("Fetch #{} for review", pr.number)),
                        )
                        .child(
                            div()
                                .min_w(px(40.))
                                .flex_shrink_1()
                                .text_size(px(TEXT_S))
                                .text_color(t.text3)
                                .child(truncated(pr.title.clone())),
                        ),
                )
                .child(
                    h_flex()
                        .gap(px(8.))
                        .mt(px(10.))
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_size(px(TEXT_S))
                                .text_color(t.text2)
                                .child("Local bookmark"),
                        )
                        .child(
                            field(&self.review_name, window, cx)
                                .flex_1()
                                .font_family(t.mono.clone()),
                        )
                        .child(
                            btn(
                                "review-fetch",
                                if self.review_busy {
                                    "Fetching…"
                                } else {
                                    "Fetch"
                                },
                            )
                            .primary()
                            .disabled(self.review_busy || empty || taken)
                            .on_click(cx.listener(|this, _, _, cx| this.fetch_for_review(cx))),
                        )
                        .child(
                            btn("review-workspace", "New workspace…")
                                .disabled(self.review_busy)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.app.update(cx, |m, cx| m.show_request(url.clone(), cx))
                                })),
                        )
                        .child(
                            btn("review-cancel", "Cancel")
                                .ghost()
                                .disabled(self.review_busy)
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.close_review_panel(cx)),
                                ),
                        ),
                );
            if taken {
                panel = panel.child(
                    div()
                        .mt(px(8.))
                        .text_size(px(TEXT_S))
                        .text_color(t.warn)
                        .child("This bookmark already exists. Choose another name."),
                );
            }
            if let Some(error) = &self.review_error {
                panel = panel.child(
                    div()
                        .mt(px(8.))
                        .text_size(px(TEXT_S))
                        .text_color(t.danger)
                        .child(error.clone()),
                );
            }
            page = page.child(panel);
        }
        if let Some((bookmark, target)) = self.review_done.clone() {
            let mut line = h_flex()
                .flex_shrink_0()
                .gap(px(8.))
                .py(px(6.))
                .px(px(16.))
                .border_b_1()
                .border_color(t.border2)
                .text_size(px(TEXT_S))
                .text_color(t.text2)
                .child("Fetched into")
                .child(ref_label(None, bookmark, cx));
            if let Some(target) = target {
                line = line.child(self.text_button(
                    "review-open",
                    "Open in workbench ↗",
                    move |this, _, cx| {
                        this.app
                            .update(cx, |model, cx| model.reveal_change(target.clone(), cx));
                    },
                    cx,
                ));
            }
            page = page.child(line);
        }
        if let Some(note) = &self.rerun_note {
            page = page.child(notice(note.clone(), false));
        }

        let Some((prs, owner)) = source.filter(|_| count > 0) else {
            return page
                .child(
                    div()
                        .py(px(10.))
                        .px(px(16.))
                        .text_size(px(TEXT_S))
                        .text_color(t.text3)
                        .child(if prs_loading {
                            "Finding pull requests…"
                        } else if !query.is_empty() {
                            "No open pull requests match. Press Escape in the search field to clear it."
                        } else {
                            "No open pull requests."
                        }),
                )
                .into_any_element();
        };
        let list = gpui::uniform_list(
            "review-list",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|i| {
                        let index = matches.as_ref().map_or(i, |ids| ids[i]);
                        this.review_row(&prs.report.prs[index], &owner, cx)
                    })
                    .collect()
            }),
        );
        page.child(
            div()
                .relative()
                .flex_1()
                .min_h_0()
                .child(
                    crate::ui::vertical_only(list)
                        .track_scroll(&self.review_scroll)
                        .size_full(),
                )
                .child(scrollbar(
                    "review-scrollbar",
                    &self.review_scroll.0.borrow().base_handle,
                )),
        )
        .into_any_element()
    }

    fn review_row(&self, pr: &PrSummary, owner: &str, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx);
        let number = pr.number;
        let mut actions = h_flex().flex_shrink_0().gap(px(4.));
        if crate::logic::menu::can_rerun(pr) {
            actions = actions.child(
                btn(
                    SharedString::from(format!("review-rerun-{number}")),
                    "Re-run CI",
                )
                .ghost()
                .disabled(self.rerun_busy.is_some())
                .on_click(cx.listener(move |this, _, _, cx| this.rerun_ci(number, cx))),
            );
        }
        let fetch = pr.clone();
        actions = actions.child(
            btn(
                SharedString::from(format!("review-fetch-{number}")),
                "Fetch for review",
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_review_panel(fetch.clone(), window, cx)
            })),
        );
        let mut line = h_flex()
            .id(SharedString::from(format!("review-row-{number}")))
            .debug_selector(move || format!("review-row-{number}"))
            .w_full()
            .flex_shrink_0()
            .gap(px(12.))
            .h(px(48.))
            .py(px(5.))
            .pl(px(16.))
            .pr(px(12.))
            .border_b_1()
            .border_color(t.border2)
            .hover(|style| style.bg(t.bg_hover))
            .on_mouse_down(
                gpui::MouseButton::Right,
                crate::views::menu::pr_menu(number),
            )
            .child(
                div()
                    .w(px(44.))
                    .flex_shrink_0()
                    .font_family(t.mono.clone())
                    .text_size(px(TEXT_S))
                    .text_color(t.text3)
                    .child(format!("#{number}")),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(1.))
                    .child(
                        div()
                            .id(SharedString::from(format!("review-title-{number}")))
                            .role(gpui::Role::Button)
                            .aria_label(format!("#{number} {}", pr.title))
                            .aria_description("Show checks")
                            .tabbable(cx)
                            .min_w_0()
                            .text_size(px(TEXT_M))
                            .text_color(t.text1)
                            .cursor_pointer()
                            .hover(|style| style.text_color(t.accent_strong))
                            .tooltip(tooltip("Show checks"))
                            .on_click(crate::views::feedback::show(number))
                            .child(truncated(pr.title.clone())),
                    )
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .min_w_0()
                            .text_size(px(TEXT_XS))
                            .text_color(t.text3)
                            .child(div().flex_shrink_0().child(if pr.is_draft {
                                "Draft"
                            } else {
                                "Open"
                            }))
                            .when_some(pr.author.as_ref(), |row, author| {
                                row.child(
                                    div().max_w(px(132.)).child(truncated(format!("@{author}"))),
                                )
                            })
                            .child(div().w(px(1.)).h(px(9.)).flex_shrink_0().bg(t.border1))
                            .child(
                                div()
                                    .min_w(px(40.))
                                    .flex_shrink_1()
                                    .font_family(t.mono.clone())
                                    .child(truncated(format!(
                                        "{} → {}",
                                        review_head(pr, owner),
                                        pr.base_branch
                                    ))),
                            ),
                    ),
            );
        if let Some(checks) = checks_glyph(pr.checks) {
            line = line.child(
                div()
                    .id(SharedString::from(format!("review-checks-{number}")))
                    .w(px(16.))
                    .flex_shrink_0()
                    .flex()
                    .justify_center()
                    .text_size(px(TEXT_S))
                    .text_color(t.tone(checks.tone))
                    .tooltip(tooltip(checks.label))
                    .child(checks.glyph),
            );
        }
        line.child(actions).into_any_element()
    }
}
