//! The plan under the line: every step the round will take, in order,
//! the rules it runs by, and what is worth knowing — or, once it ran,
//! what each step did. The verdict above says where things stand; this is
//! the fine print, in full and in view.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, SharedString};
use jiji_forge::{
    AutoLandStatus, MergeMethod, PublishStack, SubmitAction, SubmitOptions, SubmitStepStatus,
};

use crate::logic::landing::{sentence, steps_label};
use crate::logic::publish::{
    comment_preview, land_action_text, ship_action_text, stack_link_after_click, stack_link_wanted,
    submit_action_text, submit_step_text, take_over_action_text,
};
use crate::theme::{theme, Theme, RADIUS_M, TEXT_S, TEXT_XS};
use crate::ui::{
    checkbox, h_flex, icon, segmented, v_flex, wrapped, IconName, Segment, Tabular as _,
};
use crate::views::publish::{Mode, PublishView};

/// One step of a run, and what became of it once it ran.
type Ran = (SubmitStepStatus, String, Option<String>);

/// What the plan section shows, in its two columns.
#[derive(Default)]
struct Sections {
    steps: Option<(&'static str, Vec<String>)>,
    ran: Option<(&'static str, Vec<Ran>)>,
    side: Vec<AnyElement>,
}

impl PublishView {
    /// A section's heading: what it is and how much of it there is.
    fn heading(&self, title: &'static str, aside: Option<String>, cx: &Context<Self>) -> gpui::Div {
        let t = theme(cx);
        h_flex()
            .gap(px(8.))
            .h(px(24.))
            .mb(px(6.))
            .text_size(px(TEXT_S))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text2)
                    .child(title),
            )
            .children(aside.map(|aside| div().text_color(t.text3).tabular().child(aside)))
    }

    /// A paragraph that wraps to the room it has.
    fn para(&self, text: impl Into<SharedString>, size: f32, ink: gpui::Hsla) -> gpui::Div {
        div()
            .flex()
            .flex_1()
            .min_w_0()
            .text_size(px(size))
            .line_height(gpui::relative(1.5))
            .text_color(ink)
            .child(wrapped(text))
    }

    /// The steps a run will take, numbered on a hairline.
    fn step_list(&self, steps: Vec<String>, cx: &Context<Self>) -> gpui::Div {
        let t = theme(cx);
        let mut list = div();
        let last = steps.len().saturating_sub(1);
        for (index, step) in steps.into_iter().enumerate() {
            list = list.child(
                div()
                    .relative()
                    .flex()
                    .flex_row()
                    .gap(px(10.))
                    .pb(px(if index == last { 0. } else { 8. }))
                    .when(index != last, |row| {
                        row.child(
                            div()
                                .absolute()
                                .left(px(9.))
                                .top(px(20.))
                                .bottom(px(0.))
                                .w(px(1.))
                                .bg(t.border1),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(19.))
                            .rounded(px(10.))
                            .border_1()
                            .border_color(t.border1)
                            .bg(t.bg1)
                            .text_size(px(TEXT_XS - 1.))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(t.text3)
                            .tabular()
                            .child((index + 1).to_string()),
                    )
                    .child(
                        div()
                            .pt(px(1.))
                            .flex()
                            .flex_1()
                            .min_w_0()
                            .child(self.para(step, TEXT_S, t.text1)),
                    ),
            );
        }
        list
    }

    /// The steps of a run that happened, each with how it went.
    pub(in crate::views::publish) fn ran_list(
        &self,
        steps: Vec<Ran>,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let t = theme(cx);
        let mut list = v_flex().gap(px(8.));
        for (status, text, detail) in steps {
            let (glyph, color) = match status {
                SubmitStepStatus::Done => (IconName::Check, t.ok),
                SubmitStepStatus::Failed => (IconName::Close, t.danger),
                SubmitStepStatus::Skipped => (IconName::Minus, t.text3),
            };
            let mut body = v_flex().flex_1().min_w_0().child(self.para(
                text,
                TEXT_S,
                if status == SubmitStepStatus::Skipped {
                    t.text3
                } else {
                    t.text1
                },
            ));
            if let Some(detail) = detail {
                body = body.child(self.para(
                    detail,
                    TEXT_XS,
                    if status == SubmitStepStatus::Failed {
                        t.danger
                    } else {
                        t.text3
                    },
                ));
            }
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(10.))
                    .child(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .items_center()
                            .justify_center()
                            .size(px(19.))
                            .rounded(px(10.))
                            .bg(Theme::fade(color, if t.is_dark() { 0.16 } else { 0.12 }))
                            .child(icon(glyph, 11., color)),
                    )
                    .child(div().pt(px(1.)).flex().flex_1().min_w_0().child(body)),
            );
        }
        list
    }

    /// Notes worth knowing, each a line in the warning's voice.
    fn notes(
        &self,
        title: &'static str,
        notes: Vec<String>,
        warn: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let mut list = v_flex().gap(px(6.));
        for note in notes {
            let note = sentence(&note);
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(8.))
                    .child(div().pt(px(2.)).child(icon(
                        if warn {
                            IconName::CircleAlert
                        } else {
                            IconName::Dot
                        },
                        12.,
                        if warn { t.warn } else { t.text3 },
                    )))
                    .child(self.para(note, TEXT_S, t.text2)),
            );
        }
        v_flex()
            .child(self.heading(title, None, cx))
            .child(list)
            .into_any_element()
    }

    /// How a land merges: the method, and whether to go past checks.
    fn merge_rules(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx);
        let view = cx.entity().downgrade();
        let method = self.land_method;
        let bypass = self.land_bypass;
        let methods = v_flex()
            .gap(px(10.))
            .child(self.heading("Merge rules", None, cx))
            .child(h_flex().child(segmented(
                "land-method",
                "Merge method",
                vec![
                    Segment::text(None, "Auto"),
                    Segment::text(Some(MergeMethod::Squash), "Squash"),
                    Segment::text(Some(MergeMethod::Rebase), "Rebase"),
                    Segment::text(Some(MergeMethod::Merge), "Merge"),
                ],
                &method,
                cx,
                move |picked, _, cx| {
                    let picked = *picked;
                    let _ = view.update(cx, |this, cx| {
                        if this.executing() {
                            return;
                        }
                        this.land_method = picked;
                        this.replan_land(cx);
                    });
                },
            )));
        if self.provider(cx) != jiji_forge::ForgeProvider::GitHub {
            return methods.child(self.para("Auto chooses an available merge method. Each request must pass its checks before landing.",TEXT_XS,t.text3)).into_any_element();
        }
        methods
            .child(
                h_flex()
                    .gap(px(8.))
                    .text_size(px(TEXT_S))
                    .text_color(if bypass { t.warn } else { t.text2 })
                    .child(
                        checkbox(
                            "land-bypass",
                            "Bypass checks & reviews",
                            Some(bypass),
                            cx,
                            cx.listener(|this, _, _, cx| {
                                if this.executing() {
                                    return;
                                }
                                this.land_bypass = !this.land_bypass;
                                this.replan_land(cx);
                            }),
                        )
                        .child("Bypass checks & reviews"),
                    ),
            )
            .child(self.para(
                "Auto picks squash, then rebase, then a merge commit, from what the repository \
                 allows. Bypass goes past checks, reviews and the merge queue where GitHub lets \
                 you.",
                TEXT_XS,
                t.text3,
            ))
            .into_any_element()
    }

    fn land_sections(&self, job: Option<&AutoLandStatus>, cx: &mut Context<Self>) -> Sections {
        let mut sections = Sections::default();
        if let Some(status) = job.filter(|status| status.live) {
            if let Some(outcome) = &status.record.state.last_outcome {
                let remote = self.job_remote(cx);
                sections.ran = Some((
                    "Last round",
                    outcome
                        .steps
                        .iter()
                        .map(|step| {
                            (
                                step.status,
                                land_action_text(&step.action, &remote),
                                step.detail.clone(),
                            )
                        })
                        .collect(),
                ));
            }
            return sections;
        }
        if self.land.loading {
            return sections;
        }
        if let Some(outcome) = &self.land.outcome {
            let remote = self
                .land
                .plan
                .as_ref()
                .map_or_else(|| self.job_remote(cx), |plan| plan.remote.clone());
            sections.ran = Some((
                "This round",
                outcome
                    .steps
                    .iter()
                    .map(|step| {
                        (
                            step.status,
                            land_action_text(&step.action, &remote),
                            step.detail.clone(),
                        )
                    })
                    .collect(),
            ));
            return sections;
        }
        let Some(plan) = &self.land.plan else {
            return sections;
        };
        if !plan.actions.is_empty() {
            sections.steps = Some((
                "This round",
                plan.actions
                    .iter()
                    .map(|action| land_action_text(action, &plan.remote))
                    .collect(),
            ));
        }
        sections.side.push(self.merge_rules(cx));
        let mut notes = plan.warnings.clone();
        if plan
            .segments
            .iter()
            .any(|segment| segment.pr.as_ref().is_some_and(|pr| pr.is_draft))
        {
            notes.push("Draft pull requests are marked ready as they land.".to_owned());
        }
        if !notes.is_empty() {
            sections.side.push(self.notes("Notes", notes, true, cx));
        }
        sections
    }

    fn publish_sections(&self, stack: &PublishStack, cx: &mut Context<Self>) -> Sections {
        let t = theme(cx);
        let mut sections = Sections::default();
        if self.submit.loading {
            return sections;
        }
        if let Some(outcome) = &self.submit.outcome {
            let remote = self
                .submit
                .plan
                .as_ref()
                .map_or_else(|| self.job_remote(cx), |plan| plan.remote.clone());
            sections.ran = Some((
                "This publish",
                outcome
                    .steps
                    .iter()
                    .map(|step| {
                        (
                            step.status,
                            match &self.submit.plan {
                                Some(plan) => submit_step_text(plan, &step.action),
                                None => submit_action_text(&step.action, &remote),
                            },
                            step.detail.clone(),
                        )
                    })
                    .collect(),
            ));
            return sections;
        }
        let Some(plan) = &self.submit.plan else {
            return sections;
        };
        if !plan.actions.is_empty() {
            sections.steps = Some((
                "This publish",
                plan.actions
                    .iter()
                    .map(|action| submit_step_text(plan, action))
                    .collect(),
            ));
        }
        let toggle = |id: &'static str, label: &'static str, checked, options: SubmitOptions| {
            h_flex()
                .gap(px(8.))
                .text_size(px(TEXT_S))
                .text_color(t.text2)
                .child(
                    checkbox(
                        id,
                        label,
                        Some(checked),
                        cx,
                        cx.listener(move |this, _, _, cx| {
                            if !this.executing() {
                                this.submit_options = options.clone();
                                if let Some(head) = this.plan_head.clone() {
                                    this.load_plan(head, cx);
                                }
                            }
                        }),
                    )
                    .child(label),
                )
        };
        if plan
            .actions
            .iter()
            .any(|step| matches!(step, SubmitAction::CreatePr { .. }))
        {
            sections.side.push(
                toggle(
                    "submit-draft",
                    "Open new pull requests as drafts",
                    plan.options.draft,
                    SubmitOptions {
                        draft: !plan.options.draft,
                        ..self.submit_options.clone()
                    },
                )
                .into_any_element(),
            );
        }
        // GitHub's own stack: offered once there are two pull requests to
        // link, and always while one exists to dissolve.
        let linked = stack.github_stack.is_some();
        if self.provider(cx) == jiji_forge::ForgeProvider::GitHub
            && (plan.segments.len() >= 2 || linked)
        {
            let wanted = stack_link_wanted(plan, linked);
            sections.side.push(
                v_flex()
                    .gap(px(8.))
                    .child(
                        self.heading(
                            "GitHub stack",
                            Some(
                                match (linked, wanted) {
                                    (true, true) => "Linked",
                                    (true, false) => "Will be dissolved",
                                    (false, true) => "Will be linked",
                                    (false, false) => "Not linked",
                                }
                                .to_owned(),
                            ),
                            cx,
                        ),
                    )
                    .child(toggle(
                        "submit-stack-link",
                        "Link as a GitHub stack",
                        wanted,
                        SubmitOptions {
                            stack: stack_link_after_click(linked, wanted),
                            ..self.submit_options.clone()
                        },
                    ))
                    .child(self.para(
                        "GitHub shows the pull requests as one stack and lands them together. \
                         It has no auto-merge for stacked pull requests, and other tools must \
                         merge them through its newer merge endpoint.",
                        TEXT_XS,
                        t.text3,
                    ))
                    .into_any_element(),
            );
        }
        if let Some(preview) = &plan.stack_comment_preview {
            let text = comment_preview(preview);
            sections.side.push(
                self.disclosure(
                    "submit-comment",
                    "Stack comment preview",
                    None,
                    |_| {
                        div()
                            .my(px(4.))
                            .p(px(10.))
                            .rounded(px(RADIUS_M))
                            .bg(t.bg_well)
                            .font_family(t.mono.clone())
                            .text_size(px(TEXT_XS))
                            .line_height(gpui::relative(1.5))
                            .text_color(t.text2)
                            .child(text)
                            .into_any_element()
                    },
                    cx,
                )
                .into_any_element(),
            );
        }
        let mut notes = plan.warnings.clone();
        if let Some(path) = &plan.pr_template_path {
            notes.push(format!("New descriptions start from {path}."));
        }
        if !notes.is_empty() {
            sections
                .side
                .push(self.notes("Notes", notes, !plan.warnings.is_empty(), cx));
        }
        sections
    }

    fn ship_sections(&self, cx: &mut Context<Self>) -> Sections {
        let mut sections = Sections::default();
        if let Some(outcome) = &self.ship.outcome {
            sections.ran = Some((
                "This ship",
                outcome
                    .steps
                    .iter()
                    .map(|step| {
                        (
                            step.status,
                            ship_action_text(&step.action),
                            step.detail.clone(),
                        )
                    })
                    .collect(),
            ));
            return sections;
        }
        let Some(plan) = &self.ship.plan else {
            return sections;
        };
        if !plan.actions.is_empty() {
            sections.steps = Some((
                "This ship",
                plan.actions.iter().map(ship_action_text).collect(),
            ));
        }
        if !plan.warnings.is_empty() {
            sections
                .side
                .push(self.notes("Notes", plan.warnings.clone(), true, cx));
        }
        sections
    }

    fn take_over_sections(&self, cx: &mut Context<Self>) -> Sections {
        let mut sections = Sections::default();
        let Some(plan) = &self.takeover.plan else {
            return sections;
        };
        if let Some(outcome) = &self.takeover.outcome {
            sections.ran = Some((
                "What ran",
                outcome
                    .steps
                    .iter()
                    .map(|step| {
                        (
                            step.status,
                            take_over_action_text(&step.action),
                            step.detail.clone(),
                        )
                    })
                    .collect(),
            ));
            return sections;
        }
        if !plan.blockers.is_empty() {
            return sections;
        }
        sections.steps = Some((
            if plan.giving_back {
                "Giving back"
            } else {
                "Taking over"
            },
            plan.actions.iter().map(take_over_action_text).collect(),
        ));
        // What it means, in full and in view: nothing of it is folded away.
        if !plan.warnings.is_empty() {
            sections
                .side
                .push(self.notes("What this means", plan.warnings.clone(), false, cx));
        }
        sections
    }

    pub(in crate::views::publish) fn finished(&self) -> Option<(&'static str, bool)> {
        match self.mode {
            Mode::Land => Some(("Landing", self.land.outcome.as_ref()?.failed)),
            Mode::Ship => Some(("Ship", self.ship.outcome.as_ref()?.failed)),
            Mode::Publish => None,
        }
    }

    /// The stack itself may have disappeared into trunk. Keep the steps
    /// visible until the user dismisses them or chooses another stack.
    pub(super) fn finished_stack(
        &self,
        action: &str,
        failed: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let sections = if self.mode == Mode::Ship {
            self.ship_sections(cx)
        } else {
            self.land_sections(None, cx)
        };
        let summary = format!(
            "{action} {}",
            if failed { "interrupted" } else { "complete" }
        );
        let done = Box::new(
            |this: &mut Self, _: &mut gpui::Window, cx: &mut Context<Self>| {
                this.ship.outcome = None;
                this.land.outcome = None;
                this.selected = None;
                this.settle_selection(cx);
                cx.notify();
            },
        );
        let body = div()
            .p(px(16.))
            .children(sections.ran.map(|(_, steps)| self.ran_list(steps, cx)));
        v_flex()
            .debug_selector(|| "finished-stack".into())
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(self.notice("finished", summary, failed, Some(("Done", done)), cx))
            .child(self.chain_body(body))
            .into_any_element()
    }

    /// The plan section under the line, or nothing when there is no plan
    /// to show.
    pub(super) fn render_details(
        &self,
        stack: &PublishStack,
        job: Option<&AutoLandStatus>,
        wide: bool,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = theme(cx);
        let sections = if self.takeover_for.is_some() {
            self.take_over_sections(cx)
        } else if self.needs_connection(cx) || stack.submit_head.is_none() {
            Sections::default()
        } else {
            match self.mode {
                Mode::Land => self.land_sections(job, cx),
                Mode::Publish => self.publish_sections(stack, cx),
                Mode::Ship => self.ship_sections(cx),
            }
        };
        let mut main = v_flex().flex_1().min_w_0().max_w(px(640.));
        let mut any = false;
        if let Some((title, steps)) = sections.ran {
            any = true;
            let count = steps.len();
            main = main
                .child(self.heading(title, Some(steps_label(count)), cx))
                .child(self.ran_list(steps, cx));
        } else if let Some((title, steps)) = sections.steps {
            any = true;
            let count = steps.len();
            main = main
                .child(self.heading(title, Some(steps_label(count)), cx))
                .child(self.step_list(steps, cx));
        }
        if !any && sections.side.is_empty() {
            return None;
        }
        let body = if wide && !any {
            // Nothing to list: the rules and notes side by side.
            let mut row = div().flex().flex_row().items_start().gap(px(48.));
            for section in sections.side {
                row = row.child(
                    v_flex()
                        .w(px(320.))
                        .flex_shrink_1()
                        .min_w_0()
                        .child(section),
                );
            }
            row
        } else if wide {
            div()
                .flex()
                .flex_row()
                .items_start()
                .gap(px(40.))
                .child(main)
                .child(
                    v_flex()
                        .gap(px(22.))
                        .w(px(300.))
                        .flex_shrink_0()
                        .children(sections.side),
                )
        } else {
            let side = v_flex().gap(px(22.)).children(sections.side);
            div()
                .flex()
                .flex_col()
                .gap(px(22.))
                .when(any, |col| col.child(main))
                .child(side)
        };
        Some(
            div()
                .mt(px(4.))
                .pt(px(18.))
                .px(px(16.))
                .pb(px(28.))
                .border_t_1()
                .border_color(t.border2)
                .child(body)
                .into_any_element(),
        )
    }
}
