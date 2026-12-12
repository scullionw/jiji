//! The verdict: the band under a stack's header that says where the stack
//! stands — ready, waiting on GitHub, held by something to fix — in a
//! title and one sentence, lists what is in the way, and holds the button
//! that acts. Every mode (land, publish, ship, taking a pull request over)
//! states itself here in the same shape.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, Hsla, SharedString};
use jiji_core::snapshot::RepoSnapshot;
use jiji_forge::{AutoLandStatus, LandSegmentStatus, PublishStack, ReviewDecision};

use crate::logic::autoland::{can_queue, story};
use crate::logic::landing::{
    land_lede, land_standing, land_title, needs_publish, publish_lede, publish_title, sentence,
    ship_lede, Standing,
};
use crate::logic::publish::{job_title, manual_land_label, other_pr};
use crate::theme::{theme, Theme, RADIUS_M, TEXT_HEAD, TEXT_M, TEXT_S, TEXT_XS};
use crate::ui::{btn, h_flex, icon, v_flex, IconName, NodeExt as _};
use crate::views::publish::{Mode, Page, PublishView};

/// The tile's mark: a glyph, or something at work.
enum Glyph {
    Icon(IconName),
    Turning,
    Beating,
}

/// What one line under the verdict says, and in what voice.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Say {
    /// Someone has to act.
    Fix,
    /// Waiting clears it.
    Wait,
    /// A fetch clears it.
    Fetch,
    /// Worth knowing.
    Heed,
}

struct Item {
    say: Say,
    text: String,
    fix: Option<AnyElement>,
}

struct Verdict {
    color: Hsla,
    glyph: Glyph,
    title: SharedString,
    lede: Option<String>,
    items: Vec<Item>,
    error: Option<(String, Option<AnyElement>)>,
    actions: Vec<AnyElement>,
    footnote: Option<&'static str>,
}

impl Verdict {
    fn new(color: Hsla, glyph: Glyph, title: impl Into<SharedString>) -> Self {
        Self {
            color,
            glyph,
            title: title.into(),
            lede: None,
            items: Vec::new(),
            error: None,
            actions: Vec::new(),
            footnote: None,
        }
    }

    fn lede(mut self, text: impl Into<String>) -> Self {
        self.lede = Some(text.into());
        self
    }

    fn item(mut self, say: Say, text: impl Into<String>) -> Self {
        self.items.push(Item {
            say,
            text: text.into(),
            fix: None,
        });
        self
    }

    fn action(mut self, button: impl IntoElement) -> Self {
        self.actions.push(button.into_any_element());
        self
    }
}

impl PublishView {
    fn draw_verdict(&self, verdict: Verdict, cx: &Context<Self>) -> AnyElement {
        let t = theme(cx);
        let color = verdict.color;
        let tile = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .size(px(34.))
            .rounded(px(RADIUS_M + 2.))
            .bg(Theme::fade(color, if t.is_dark() { 0.16 } else { 0.12 }))
            .child(match verdict.glyph {
                Glyph::Icon(glyph) => icon(glyph, 18., color).into_any_element(),
                Glyph::Turning => crate::ui::motion::spinning(icon(IconName::Refresh, 16., color))
                    .into_any_element(),
                Glyph::Beating => crate::ui::motion::pulse_dot(color, 10.).into_any_element(),
            });
        let mut words = v_flex().flex_1().min_w_0().child(
            div()
                .id("verdict-title")
                .role(gpui::Role::Heading)
                .aria_level(3)
                .aria_label(verdict.title.clone())
                .min_h(px(22.))
                .text_size(px(TEXT_HEAD))
                .line_height(px(22.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(t.text1)
                .child(verdict.title),
        );
        if let Some(lede) = verdict.lede {
            // Read out as it changes: a plan coming in turns "Checking
            // readiness" into where the stack stands.
            words = words.child(
                div()
                    .id("verdict-lede")
                    .status(lede.clone())
                    .mt(px(3.))
                    .text_size(px(TEXT_M))
                    .line_height(gpui::relative(1.5))
                    .text_color(t.text2)
                    .child(lede),
            );
        }
        if !verdict.items.is_empty() {
            let mut list = v_flex().mt(px(10.)).gap(px(6.));
            for (ix, item) in verdict.items.into_iter().enumerate() {
                let (glyph, glyph_color, ink) = match item.say {
                    Say::Fix => (IconName::CircleAlert, t.danger, t.text1),
                    Say::Wait => (IconName::Clock, t.warn, t.text1),
                    Say::Fetch => (IconName::Refresh, t.accent_strong, t.text1),
                    Say::Heed => (IconName::ShieldAlert, t.warn, t.text2),
                };
                list = list.child(
                    div()
                        .id(("verdict-item", ix))
                        .role(gpui::Role::Label)
                        .aria_label(item.text.clone())
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap(px(8.))
                        .text_size(px(TEXT_S))
                        .line_height(gpui::relative(1.5))
                        .child(div().pt(px(2.)).child(icon(glyph, 13., glyph_color)))
                        .child(div().flex_1().min_w_0().text_color(ink).child(item.text))
                        .children(item.fix.map(|fix| div().flex_shrink_0().child(fix))),
                );
            }
            words = words.child(list);
        }
        if let Some((error, retry)) = verdict.error {
            words = words.child(
                div()
                    .mt(px(10.))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(px(8.))
                    .text_size(px(TEXT_S))
                    .line_height(gpui::relative(1.5))
                    .child(
                        div()
                            .pt(px(2.))
                            .child(icon(IconName::CircleAlert, 13., t.danger)),
                    )
                    .child(
                        div()
                            .id("verdict-error")
                            .alert(error.clone())
                            .flex_1()
                            .min_w_0()
                            .text_color(t.danger)
                            .child(error),
                    )
                    .children(retry.map(|retry| div().flex_shrink_0().child(retry))),
            );
        }
        let mut side = v_flex().flex_shrink_0().items_end().gap(px(6.));
        if !verdict.actions.is_empty() {
            side = side.child(h_flex().gap(px(8.)).children(verdict.actions));
        }
        if let Some(footnote) = verdict.footnote {
            side = side.child(
                div()
                    .max_w(px(300.))
                    .text_size(px(TEXT_XS))
                    .text_color(t.text3)
                    .child(footnote),
            );
        }
        div()
            .id("verdict")
            .flex()
            .flex_row()
            .flex_shrink_0()
            .items_start()
            .gap(px(14.))
            .pl(px(16.))
            .pr(px(16.))
            .pt(px(14.))
            .pb(px(16.))
            .border_b_1()
            .border_color(t.border2)
            .child(tile)
            .child(words)
            .child(side)
            .into_any_element()
    }

    /// Where the selected stack stands, for whatever the detail is doing.
    pub(super) fn render_verdict(
        &self,
        stack: &PublishStack,
        snapshot: &RepoSnapshot,
        job: Option<&AutoLandStatus>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let verdict = if self.takeover_for.is_some() {
            self.take_over_verdict(cx)
        } else if self.needs_connection(cx) {
            self.connect_verdict(stack, snapshot, cx)
        } else if stack.submit_head.is_none() {
            self.remote_verdict(stack, cx)
        } else {
            match self.mode {
                Mode::Land => self.land_verdict(stack, snapshot, job, cx),
                Mode::Publish => self.publish_verdict(stack, cx),
                Mode::Ship => self.ship_verdict(cx),
            }
        };
        self.draw_verdict(verdict, cx)
    }

    fn connect_verdict(
        &self,
        stack: &PublishStack,
        snapshot: &RepoSnapshot,
        cx: &mut Context<Self>,
    ) -> Verdict {
        let t = theme(cx);
        if let (Some((remote, None)), Some(head)) = (
            jiji_forge::ship_target(&snapshot.git_remotes),
            stack.head_change.clone(),
        ) {
            return Verdict::new(
                t.text2,
                Glyph::Icon(IconName::ArrowUp),
                format!("Ship directly to {}", snapshot.trunk_bookmark),
            )
            .lede(format!(
                "Fetch from {} and preview the changes before pushing.",
                remote.name
            ))
            .action(
                btn("preview-ship", "Preview ship")
                    .primary()
                    .large()
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.load_ship_plan(head.clone(), cx)),
                    ),
            );
        }
        Verdict::new(t.text2, Glyph::Icon(IconName::Lock), "Connect to GitHub")
            .lede("Sign in to see checks, reviews and how this stack can land.")
            .action(
                btn("plan-connect", "Connect GitHub")
                    .primary()
                    .large()
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.connection.open(window, cx);
                        cx.notify();
                    })),
            )
    }

    /// A stack that is only on GitHub: someone else's, or one whose
    /// branches are not bookmarks here.
    fn remote_verdict(&self, stack: &PublishStack, cx: &mut Context<Self>) -> Verdict {
        let t = theme(cx);
        let pr = stack.segments.last().and_then(|segment| segment.pr.clone());
        // Its bottom pull request rests on trunk or on a stack that is
        // here, so that is the one that can be taken over; one above it
        // follows once the one below is a bookmark here.
        let bottom = stack
            .segments
            .first()
            .and_then(|segment| segment.pr.as_ref())
            .map(|pr| pr.number);
        let mut verdict = Verdict::new(t.text2, Glyph::Icon(IconName::ArrowDown), "On GitHub only")
            .lede(
                "Fetch its head to review it here, or take it over to publish and land it as \
                 your own.",
            );
        if let Some(number) = bottom {
            verdict = verdict.action(
                btn("plan-take-over", format!("Take over #{number}\u{2026}"))
                    .large()
                    .on_click(cx.listener(move |this, _, _, cx| this.ask_take_over(number, cx))),
            );
        }
        verdict.action(
            btn("plan-fetch", "Fetch for review")
                .primary()
                .large()
                .on_click(cx.listener(move |this, _, window, cx| {
                    if let Some(pr) = pr.clone() {
                        this.page = Page::Review;
                        this.open_review_panel(pr, window, cx);
                    }
                })),
        )
    }

    fn check_again(
        &self,
        id: &'static str,
        label: &'static str,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        btn(id, label)
            .large()
            .disabled(self.executing())
            .on_click(cx.listener(|this, _, _, cx| this.refresh_selected(cx)))
            .into_any_element()
    }

    fn land_verdict(
        &self,
        stack: &PublishStack,
        snapshot: &RepoSnapshot,
        job: Option<&AutoLandStatus>,
        cx: &mut Context<Self>,
    ) -> Verdict {
        let t = theme(cx);
        let executing = self.executing();
        let job_active = self.job_active(cx);
        if let Some(status) = job.filter(|status| status.live) {
            let stopping = self.app.read(cx).autoland.stopping;
            let app = self.app.clone();
            let mut verdict = Verdict::new(t.accent_strong, Glyph::Beating, job_title(status))
                .lede(story(status))
                .action(
                    div().debug_selector(|| "verdict-job-stop".into()).child(
                        btn("job-stop", if stopping { "Stopping…" } else { "Stop" })
                            .large()
                            .disabled(stopping)
                            .on_click(move |_, _, cx| {
                                app.update(cx, |model, cx| model.stop_autoland(cx))
                            }),
                    ),
                );
            verdict.footnote = Some(
                "Jiji lands each pull request as GitHub clears it. Keep this repository open.",
            );
            if status.record.state.options.bypass {
                verdict = verdict.item(
                    Say::Heed,
                    crate::logic::publish::autoland_options_story(&status.record.state.options),
                );
            }
            return verdict;
        }
        if self.land_loading {
            return Verdict::new(t.accent_strong, Glyph::Turning, "Checking readiness…")
                .lede("Reading checks, reviews and branches from GitHub.");
        }
        if let Some(outcome) = &self.land_outcome {
            let mut verdict = if outcome.failed {
                Verdict::new(
                    t.danger,
                    Glyph::Icon(IconName::CircleAlert),
                    "Round interrupted",
                )
                .lede("What finished is kept. Look at the steps below, then check again.")
            } else {
                Verdict::new(t.ok, Glyph::Icon(IconName::Check), "Round complete")
                    .lede("Check the stack for its next landing step.")
            };
            verdict = verdict.action(btn("land-again", "Check again").primary().large().on_click(
                cx.listener(|this, _, _, cx| {
                    if let Some(head) = this.land_for.clone() {
                        this.load_land_plan(head, cx);
                    }
                }),
            ));
            return verdict;
        }
        let Some(plan) = &self.land else {
            let mut verdict = Verdict::new(
                t.danger,
                Glyph::Icon(IconName::CircleAlert),
                "Could not check readiness",
            );
            if let Some(error) = &self.land_error {
                verdict.error = Some((
                    error.clone(),
                    Some(
                        btn("land-retry", "Try again")
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(head) = this.land_for.clone() {
                                    this.load_land_plan(head, cx);
                                }
                            }))
                            .into_any_element(),
                    ),
                ));
            } else {
                verdict = Verdict::new(t.text2, Glyph::Icon(IconName::GitMerge), "Land this stack")
                    .lede("Its plan appears here once GitHub has been asked.");
            }
            return verdict;
        };
        let standing = land_standing(plan);
        let color = standing.tone().map_or(t.accent_strong, |tone| t.tone(tone));
        let glyph = match standing {
            Standing::Ready => IconName::GitMerge,
            Standing::Handoff | Standing::Waiting => IconName::Clock,
            Standing::Blocked => IconName::CircleAlert,
            Standing::Driving => IconName::GitMerge,
            Standing::Landed => IconName::Check,
        };
        let mut verdict = Verdict::new(color, Glyph::Icon(glyph), land_title(standing))
            .lede(land_lede(plan, standing));
        for blocker in &plan.blockers {
            let say = if blocker.fetch {
                Say::Fetch
            } else if blocker.wait {
                Say::Wait
            } else {
                Say::Fix
            };
            let mut item = Item {
                say,
                text: sentence(&blocker.message),
                fix: None,
            };
            if blocker.fetch {
                let app = self.app.clone();
                item.fix = Some(
                    btn("land-fetch", "Fetch")
                        .small()
                        .on_click(move |_, _, cx| {
                            app.update(cx, |model, cx| model.check_upstream(true, cx))
                        })
                        .into_any_element(),
                );
            }
            verdict.items.push(item);
        }
        let candidate = plan
            .segments
            .iter()
            .find(|segment| {
                matches!(
                    segment.status,
                    LandSegmentStatus::Landing | LandSegmentStatus::Waiting
                )
            })
            .and_then(|segment| segment.pr.as_ref());
        if let Some(pr) = candidate.filter(|pr| {
            pr.review == ReviewDecision::ReviewRequired
                && !plan.options.bypass
                && plan.blockers.is_empty()
        }) {
            verdict = verdict.item(Say::Wait, format!("#{} is waiting for review.", pr.number));
        }
        if plan.options.bypass {
            verdict = verdict.item(
                Say::Heed,
                "Bypass is on: this merges past checks, reviews and merge queues where GitHub \
                 lets you.",
            );
        }
        let queueable = can_queue(plan) && !job_active;
        match standing {
            Standing::Ready | Standing::Handoff | Standing::Waiting => {
                if !plan.actions.is_empty() {
                    let mut land = btn(
                        "land-go",
                        if self.landing {
                            "Landing…"
                        } else {
                            manual_land_label(plan)
                        },
                    )
                    .large()
                    .disabled(executing || !plan.blockers.is_empty() || job_active)
                    .on_click(cx.listener(|this, _, _, cx| this.land_stack(cx)));
                    if !queueable {
                        land = land.primary();
                    }
                    verdict = verdict.action(land);
                }
                if queueable {
                    verdict = verdict.action(
                        btn(
                            "autoland-queue",
                            if self.queueing {
                                "Starting…"
                            } else {
                                "Auto-land when ready"
                            },
                        )
                        .primary()
                        .large()
                        .trailing(icon(IconName::ArrowRight, 14., t.accent_contrast))
                        .disabled(self.queueing || executing)
                        .on_click(cx.listener(|this, _, _, cx| this.queue_autoland(cx))),
                    );
                    verdict.footnote =
                        Some("Auto-land runs while Jiji is open. Stop it at any time.");
                }
            }
            Standing::Blocked => {
                let stale = needs_publish(
                    stack
                        .segments
                        .iter()
                        .map(|segment| segment.bookmark.as_deref()),
                    &snapshot.bookmarks,
                );
                verdict = verdict.action(self.check_again("land-recheck", "Check again", cx));
                if let (true, Some(head)) = (stale, stack.submit_head.clone()) {
                    // The fix for a branch that moved here: the publish
                    // plan, to look at before anything is pushed.
                    verdict = verdict.action(
                        div().debug_selector(|| "land-publish".into()).child(
                            btn("land-publish", "Publish updates…")
                                .primary()
                                .large()
                                .disabled(executing)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.load_plan(head.clone(), cx)
                                })),
                        ),
                    );
                }
            }
            Standing::Driving | Standing::Landed => {
                verdict = verdict.action(self.check_again("land-recheck", "Check again", cx));
            }
        }
        if job_active {
            verdict.footnote = Some("Another stack is auto-landing. Stop it to start this one.");
        }
        if let Some(error) = &self.land_error {
            verdict.error = Some((
                error.clone(),
                Some(
                    btn("land-retry", "Try again")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(head) = this.land_for.clone() {
                                this.load_land_plan(head, cx);
                            }
                        }))
                        .into_any_element(),
                ),
            ));
        } else if let Some(error) = &self.queue_error {
            verdict.error = Some((error.clone(), None));
        }
        verdict
    }

    fn publish_verdict(&self, stack: &PublishStack, cx: &mut Context<Self>) -> Verdict {
        let t = theme(cx);
        let executing = self.executing();
        let job_active = self.job_active(cx);
        let recheck = |this: &mut Self, cx: &mut Context<Self>| {
            if let Some(head) = this
                .selected_stack()
                .and_then(|stack| stack.submit_head.clone())
            {
                this.load_plan(head, cx);
            }
        };
        let published = stack.pr_count > 0;
        if self.plan_loading {
            return Verdict::new(t.accent_strong, Glyph::Turning, "Checking for updates…")
                .lede("Comparing your stack with GitHub.");
        }
        let mut verdict = if let Some(outcome) = &self.outcome {
            if outcome.failed {
                Verdict::new(
                    t.danger,
                    Glyph::Icon(IconName::CircleAlert),
                    "Publishing interrupted",
                )
                .lede("What finished is kept. Look at the steps below, then check again.")
            } else {
                Verdict::new(t.ok, Glyph::Icon(IconName::Check), "Stack published")
                    .lede("GitHub has what is here.")
            }
            .action(
                btn("submit-again", "Check again")
                    .primary()
                    .large()
                    .on_click(cx.listener(move |this, _, _, cx| recheck(this, cx))),
            )
        } else if let Some(plan) = &self.plan {
            let (color, glyph) = if !plan.blockers.is_empty() {
                (t.danger, IconName::CircleAlert)
            } else if plan.actions.is_empty() {
                (t.ok, IconName::Check)
            } else {
                (t.accent_strong, IconName::Publish)
            };
            let mut verdict =
                Verdict::new(color, Glyph::Icon(glyph), publish_title(plan, published))
                    .lede(publish_lede(plan));
            for blocker in &plan.blockers {
                verdict = verdict.item(Say::Fix, sentence(blocker));
            }
            if !plan.actions.is_empty() {
                verdict = verdict.action(
                    btn(
                        "submit-go",
                        if self.publishing {
                            "Publishing…"
                        } else if published {
                            "Publish updates"
                        } else {
                            "Publish stack"
                        },
                    )
                    .primary()
                    .large()
                    .trailing(icon(IconName::ArrowUp, 14., t.accent_contrast))
                    .disabled(executing || !plan.blockers.is_empty() || job_active)
                    .on_click(cx.listener(|this, _, _, cx| this.publish(cx))),
                );
            } else if plan.blockers.is_empty() && published {
                verdict = verdict.action(self.check_again("submit-recheck", "Check again", cx));
            }
            verdict
        } else {
            Verdict::new(
                t.text2,
                Glyph::Icon(IconName::Publish),
                if published {
                    "Update this stack"
                } else {
                    "Publish this stack"
                },
            )
        };
        if job_active && self.outcome.is_none() {
            verdict.footnote = Some("Another stack is auto-landing. Stop it to publish this one.");
        }
        if let Some(error) = &self.plan_error {
            verdict.error = Some((
                error.clone(),
                Some(
                    btn("submit-retry", "Try again")
                        .on_click(cx.listener(move |this, _, _, cx| recheck(this, cx)))
                        .into_any_element(),
                ),
            ));
        }
        verdict
    }

    fn ship_verdict(&self, cx: &mut Context<Self>) -> Verdict {
        let t = theme(cx);
        let executing = self.executing();
        let job_active = self.job_active(cx);
        if self.ship_loading {
            return Verdict::new(t.accent_strong, Glyph::Turning, "Checking trunk…")
                .lede("Fetching the latest remote state.");
        }
        let back = cx.listener(|this, _, _, cx| this.leave_ship(cx));
        let mut verdict = if let Some(outcome) = &self.ship_outcome {
            if outcome.failed {
                Verdict::new(
                    t.danger,
                    Glyph::Icon(IconName::CircleAlert),
                    "Shipping interrupted",
                )
                .lede("What finished is kept. Look at the steps below.")
            } else {
                Verdict::new(t.ok, Glyph::Icon(IconName::Check), "Shipped to trunk")
                    .lede("The stack is on trunk locally and on the remote.")
            }
            .action(btn("ship-done", "Done").large().on_click(back))
        } else if let Some(plan) = &self.ship {
            let trunk = plan.trunk_bookmark.clone();
            let mut verdict = if !plan.blockers.is_empty() {
                Verdict::new(
                    t.danger,
                    Glyph::Icon(IconName::CircleAlert),
                    "Not ready to ship",
                )
            } else if plan.actions.is_empty() {
                Verdict::new(t.ok, Glyph::Icon(IconName::Check), "Already shipped")
            } else {
                Verdict::new(
                    t.warn,
                    Glyph::Icon(IconName::ArrowUp),
                    format!("Ship to {trunk}"),
                )
            }
            .lede(ship_lede(plan));
            for blocker in &plan.blockers {
                verdict = verdict.item(Say::Fix, sentence(blocker));
            }
            verdict = verdict.action(
                btn("ship-cancel", "Cancel")
                    .large()
                    .disabled(self.shipping)
                    .on_click(back),
            );
            if !plan.actions.is_empty() {
                verdict = verdict.action(
                    btn(
                        "ship-go",
                        if self.shipping {
                            "Shipping…".to_owned()
                        } else {
                            format!("Ship to {trunk}")
                        },
                    )
                    .primary()
                    .large()
                    .disabled(executing || !plan.blockers.is_empty() || job_active)
                    .on_click(cx.listener(
                        |this, event: &gpui::ClickEvent, _, cx| {
                            // A double-click on Preview cannot also confirm it.
                            if event.click_count() < 2 {
                                this.ship_stack(cx);
                            }
                        },
                    )),
                );
            }
            verdict
        } else {
            Verdict::new(t.text2, Glyph::Icon(IconName::ArrowUp), "Ship to trunk")
                .action(btn("ship-cancel", "Cancel").large().on_click(back))
                .action(
                    btn("ship-retry", "Refresh preview")
                        .large()
                        .on_click(cx.listener(|this, _, _, cx| this.refresh_selected(cx))),
                )
        };
        if let Some(error) = &self.ship_error {
            verdict.error = Some((error.clone(), None));
        }
        verdict
    }

    fn take_over_verdict(&self, cx: &mut Context<Self>) -> Verdict {
        let t = theme(cx);
        let close = |id: &'static str, label: &'static str, cx: &mut Context<Self>| {
            btn(id, label)
                .large()
                .disabled(self.taking_over)
                .on_click(cx.listener(|this, _, _, cx| this.dismiss_take_over(cx)))
        };
        if self.takeover_loading {
            return Verdict::new(t.accent_strong, Glyph::Turning, "Reading the pull request…")
                .lede("Asking GitHub for it as it is now.");
        }
        let Some(plan) = &self.takeover else {
            let mut verdict = Verdict::new(
                t.danger,
                Glyph::Icon(IconName::CircleAlert),
                "Could not read the pull request",
            )
            .action(close("take-over-close", "Close", cx));
            if let Some(error) = &self.takeover_error {
                verdict.error = Some((error.clone(), None));
            }
            return verdict;
        };
        let who = other_pr(plan.number, plan.author.as_deref());
        if let Some(outcome) = &self.takeover_outcome {
            let title = match (outcome.failed, plan.giving_back) {
                (true, false) => "Taking over interrupted".to_owned(),
                (true, true) => "Giving back interrupted".to_owned(),
                (false, false) => format!("Took over {who}"),
                (false, true) => format!("Gave back {who}"),
            };
            return if outcome.failed {
                Verdict::new(t.danger, Glyph::Icon(IconName::CircleAlert), title)
                    .lede("What finished is kept. Look at the steps below.")
            } else {
                Verdict::new(t.ok, Glyph::Icon(IconName::Check), title).lede(if plan.giving_back {
                    "The branch is theirs again."
                } else {
                    "Its branch is a bookmark here now: publish and land it with the stack."
                })
            }
            .action(close("take-over-close", "Done", cx).primary());
        }
        let title = if plan.giving_back {
            format!("Give back {who}")
        } else {
            format!("Take over {who}")
        };
        let lede = match (plan.title.is_empty(), &plan.base_branch) {
            (false, Some(base)) => {
                format!("\u{201c}{}\u{201d} · {} → {base}", plan.title, plan.branch)
            }
            (false, None) => format!("\u{201c}{}\u{201d} · {}", plan.title, plan.branch),
            (true, _) => plan.branch.clone(),
        };
        let hue = plan
            .author
            .as_deref()
            .map_or(t.accent_strong, |login| t.identity(login));
        let mut verdict = Verdict::new(hue, Glyph::Icon(IconName::Branch), title).lede(lede);
        if !plan.blockers.is_empty() {
            for blocker in &plan.blockers {
                verdict = verdict.item(Say::Fix, sentence(blocker));
            }
            return verdict.action(close("take-over-close", "Close", cx));
        }
        verdict = verdict
            .action(close("take-over-close", "Cancel", cx))
            .action(
                btn(
                    "take-over-go",
                    match (self.taking_over, plan.giving_back) {
                        (true, false) => "Taking over…",
                        (true, true) => "Giving back…",
                        (false, false) => "Take over",
                        (false, true) => "Give back",
                    },
                )
                .primary()
                .large()
                .disabled(self.executing())
                .on_click(cx.listener(|this, _, _, cx| this.confirm_take_over(cx))),
            );
        if let Some(error) = &self.takeover_error {
            verdict.error = Some((error.clone(), None));
        }
        verdict
    }

    /// Back from the ship plan to the stack's usual one.
    pub(super) fn leave_ship(&mut self, cx: &mut Context<Self>) {
        if self.shipping {
            return;
        }
        self.ship = None;
        self.ship_outcome = None;
        self.ship_error = None;
        self.ship_loading = false;
        self.ship_seq += 1;
        if let Some(stack) = self.selected_stack().map(std::borrow::Cow::into_owned) {
            self.plan_selected(stack, cx);
        }
    }
}
