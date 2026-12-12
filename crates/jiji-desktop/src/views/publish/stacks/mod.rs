//! The Stacks page: the stack browser on the left, and for the selected
//! stack its header, the verdict that says where it stands and acts on
//! it, the stack drawn as a line into trunk, and the plan under it.

mod browser;
mod ledger;
mod plan;
mod takeover;
mod verdict;

use std::collections::HashMap;

use gpui::{div, prelude::*, px, Anchor, AnyElement, Context, FontWeight, Window};
use jiji_core::snapshot::RepoSnapshot;
use jiji_forge::{
    plan_readiness, AutoLandStatus, LandAction, LandSegment, PrReadiness, PublishStack,
    ReadinessPlan, SubmitHead, SubmitOptions,
};

use self::ledger::{Columns, Line};
use super::{Mode, Page, PublishView};
use crate::logic::landing::{job_notes, land_notes, publish_notes, ship_notes};
use crate::logic::text::counted;
use crate::theme::{theme, TEXT_L, TEXT_S, TOOLBAR_H};
use crate::ui::ScrollY as _;
use crate::ui::{
    btn, empty_state, h_flex, icon, menu_row, middot, node_mark, popover, popover_layer, scrollbar,
    segmented, tooltip, truncated, trunk_label, v_flex, IconName, Mark, Segment, Tabular as _,
};

const BROWSER_W: f32 = 280.;

impl PublishView {
    /// Selecting a stack answers a read-only plan; executing replaces it
    /// with per-step results.
    pub(super) fn select_stack(&mut self, key: &str, cx: &mut Context<Self>) {
        if self.executing() {
            return;
        }
        let Some(stack) = self.stacks.iter().find(|stack| stack.key == key).cloned() else {
            return;
        };
        self.selected = Some(stack.key.clone());
        self.through = None;
        self.plan_selected(stack, cx);
    }

    pub(super) fn target_through(&mut self, through: Option<String>, cx: &mut Context<Self>) {
        if self.executing() {
            return;
        }
        let previous = std::mem::replace(&mut self.through, through);
        if let Some(stack) = self.selected_stack().map(std::borrow::Cow::into_owned) {
            self.plan_selected(stack, cx);
        } else {
            self.through = previous;
        }
    }

    pub(super) fn plan_selected(&mut self, stack: PublishStack, cx: &mut Context<Self>) {
        self.page = Page::Stacks;
        self.mode = Mode::Publish;
        self.plan_seq += 1;
        self.land_seq += 1;
        self.ship_seq += 1;
        self.plan = None;
        self.land = None;
        self.ship = None;
        self.outcome = None;
        self.land_outcome = None;
        self.ship_outcome = None;
        self.plan_error = None;
        self.land_error = None;
        self.ship_error = None;
        self.queue_error = None;
        self.plan_loading = false;
        self.land_loading = false;
        self.ship_loading = false;
        self.land_method = None;
        self.land_bypass = false;
        self.submit_options = SubmitOptions::default();
        self.more.reset();
        // A question about a pull request belongs to the stack it was
        // asked on. What a take-over did stays on its card until it has
        // been read: the stacks are read again right after it, and the
        // selection moves with them.
        if self.takeover_outcome.is_none() {
            self.dismiss_take_over(cx);
        }
        if self.connected(cx) {
            match (stack.pr_count > 0, stack.head_bookmark, stack.submit_head) {
                (true, Some(bookmark), Some(_)) => self.load_land_plan(bookmark, cx),
                (_, _, Some(head)) => self.load_plan(head, cx),
                _ => {}
            }
        }
        cx.notify();
    }

    pub(super) fn load_plan(&mut self, head: SubmitHead, cx: &mut Context<Self>) {
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        self.mode = Mode::Publish;
        self.plan_seq += 1;
        let seq = self.plan_seq;
        self.plan_head = Some(head.clone());
        self.plan = None;
        self.outcome = None;
        self.plan_error = None;
        self.plan_loading = true;
        cx.notify();
        // What this card was told wins; untouched, the setting decides.
        let options = self
            .submit_options
            .under_setting(self.app.read(cx).link_new_stacks());
        let planned = self.app.read(cx).bg(cx, move |host| {
            host.submit_plan(&repo, &head, Some(options))
        });
        cx.spawn(async move |this, cx| {
            let result = planned.await;
            let _ = this.update(cx, |this, cx| {
                if this.plan_seq != seq {
                    return;
                }
                this.plan_loading = false;
                match result {
                    Ok(plan) => this.plan = Some(plan),
                    Err(error) => this.plan_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn publish(&mut self, cx: &mut Context<Self>) {
        let (Some(plan), Some(head), Some(repo)) = (
            self.plan.clone(),
            self.plan_head.clone(),
            self.repo_path(cx),
        ) else {
            return;
        };
        if self.publishing || !plan.blockers.is_empty() {
            return;
        }
        self.publishing = true;
        self.plan_error = None;
        cx.notify();
        let ran = self
            .app
            .read(cx)
            .bg(cx, move |host| host.submit_stack(&repo, &head, &plan));
        cx.spawn(async move |this, cx| {
            let result = ran.await;
            let _ = this.update(cx, |this, cx| {
                this.publishing = false;
                match result {
                    Ok(outcome) => {
                        this.outcome = Some(outcome);
                        // Fresh badges and PR counts follow what just
                        // landed on GitHub.
                        this.app.update(cx, |model, cx| model.refresh_forge_prs(cx));
                    }
                    Err(error) => this.plan_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn load_land_plan(&mut self, head_bookmark: String, cx: &mut Context<Self>) {
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        self.mode = Mode::Land;
        self.land_seq += 1;
        let seq = self.land_seq;
        self.land_for = Some(head_bookmark.clone());
        self.land = None;
        self.land_outcome = None;
        self.land_error = None;
        self.land_loading = true;
        cx.notify();
        let options = self.land_options();
        let planned = self.app.read(cx).bg(cx, move |host| {
            host.land_plan(&repo, &head_bookmark, Some(options))
        });
        cx.spawn(async move |this, cx| {
            let result = planned.await;
            let _ = this.update(cx, |this, cx| {
                if this.land_seq != seq {
                    return;
                }
                this.land_loading = false;
                match result {
                    Ok(plan) => this.land = Some(plan),
                    Err(error) => this.land_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn replan_land(&mut self, cx: &mut Context<Self>) {
        if let (Some(head), false) = (self.land_for.clone(), self.landing) {
            self.load_land_plan(head, cx);
        }
    }

    /// The steps republished the snapshot as they ran; pulling it once
    /// more keeps the flow self-contained, and badges and PR counts follow
    /// what just changed on GitHub.
    fn after_run(&mut self, repo: &str, cx: &mut Context<Self>) {
        self.app.update(cx, |model, cx| {
            if let Some(snapshot) = model.host.snapshot_for(repo) {
                model.apply_snapshot(snapshot, cx);
            }
            model.refresh_forge_prs(cx);
        });
    }

    pub(super) fn land_stack(&mut self, cx: &mut Context<Self>) {
        let (Some(plan), Some(head), Some(repo)) =
            (self.land.clone(), self.land_for.clone(), self.repo_path(cx))
        else {
            return;
        };
        if self.landing || !plan.blockers.is_empty() {
            return;
        }
        self.landing = true;
        self.land_error = None;
        cx.notify();
        let ran = self.app.read(cx).bg(cx, {
            let repo = repo.clone();
            move |host| host.land_stack(&repo, &head, &plan)
        });
        cx.spawn(async move |this, cx| {
            let result = ran.await;
            let _ = this.update(cx, |this, cx| {
                this.landing = false;
                match result {
                    Ok(outcome) => {
                        this.land_outcome = Some(outcome);
                        this.after_run(&repo, cx);
                    }
                    Err(error) => this.land_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn load_ship_plan(&mut self, head_change: String, cx: &mut Context<Self>) {
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        self.mode = Mode::Ship;
        self.more.reset();
        self.ship_seq += 1;
        let seq = self.ship_seq;
        self.ship = None;
        self.ship_outcome = None;
        self.ship_error = None;
        self.ship_loading = true;
        cx.notify();
        let planned = self
            .app
            .read(cx)
            .bg(cx, move |host| host.ship_plan(&repo, &head_change));
        cx.spawn(async move |this, cx| {
            let result = planned.await;
            let _ = this.update(cx, |this, cx| {
                if this.ship_seq != seq {
                    return;
                }
                this.ship_loading = false;
                match result {
                    Ok(plan) => this.ship = Some(plan),
                    Err(error) => this.ship_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn ship_stack(&mut self, cx: &mut Context<Self>) {
        let (Some(plan), Some(repo)) = (self.ship.clone(), self.repo_path(cx)) else {
            return;
        };
        if self.shipping || !plan.blockers.is_empty() || plan.actions.is_empty() {
            return;
        }
        self.shipping = true;
        self.ship_error = None;
        cx.notify();
        let ran = self.app.read(cx).bg(cx, {
            let repo = repo.clone();
            move |host| host.ship_stack(&repo, &plan)
        });
        cx.spawn(async move |this, cx| {
            let result = ran.await;
            let _ = this.update(cx, |this, cx| {
                this.shipping = false;
                match result {
                    Ok(outcome) => {
                        this.ship_outcome = Some(outcome);
                        this.after_run(&repo, cx);
                    }
                    Err(error) => {
                        this.ship = None;
                        this.ship_error = Some(error.message);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn confirm_readiness(
        &mut self,
        plan: ReadinessPlan,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let model = self.app.read(cx);
        let Some(path) = model.repo_path() else {
            return;
        };
        let Some(repo) = model.forge.status.as_ref().and_then(|s| s.repo.clone()) else {
            return;
        };
        if self.executing() || self.job_active(cx) || plan.actions.is_empty() {
            return;
        }
        let (action, title) = match plan.target {
            PrReadiness::ReadyForReview => ("Mark ready", "Mark ready for review on GitHub?"),
            PrReadiness::Draft => ("Convert to draft", "Convert to draft on GitHub?"),
        };
        let numbers = plan
            .actions
            .iter()
            .map(|step| format!("#{}", step.number()))
            .collect::<Vec<_>>()
            .join(", ");
        let detail = format!(
            "{}/{} · {numbers}\nNo branches will be pushed.",
            repo.owner, repo.name
        );
        let answer = window.prompt(
            gpui::PromptLevel::Info,
            title,
            Some(&detail),
            &[action, "Cancel"],
            cx,
        );
        cx.notify();
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let Ok(Some(task)) = this.update(cx, |this, cx| {
                if this.executing()
                    || this.job_active(cx)
                    || this.repo_path(cx).as_ref() != Some(&path)
                {
                    return None;
                }
                this.changing_readiness = true;
                cx.notify();
                let path = path.clone();
                Some(
                    this.app
                        .read(cx)
                        .bg(cx, move |host| host.set_readiness(&path, &repo, &plan)),
                )
            }) else {
                return;
            };
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.changing_readiness = false;
                if this.repo_path(cx).as_ref() == Some(&path) {
                    if let Err(err) = result {
                        this.app
                            .update(cx, |model, cx| model.set_error(err.message, cx));
                    }
                    this.refresh_selected(cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The stack's header: its mark and title, what it is, and the ways
    /// to act on it — the mode, the workbench, the rest.
    fn render_header(
        &mut self,
        stack: &PublishStack,
        snapshot: &RepoSnapshot,
        width: f32,
        hue: gpui::Hsla,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let connected = self.connected(cx);
        let executing = self.executing();
        let mark = div()
            .id("stack-mark")
            .flex()
            .flex_shrink_0()
            .w(px(14.))
            .justify_center()
            .when(stack.is_active, |el| el.tooltip(tooltip("Current stack")))
            .child(if stack.is_active {
                node_mark(Mark::WorkingCopy, t.working_copy, 13.).into_any_element()
            } else {
                node_mark(Mark::Station { filled: true }, hue, 11.).into_any_element()
            });
        let mut bar = h_flex()
            .h(px(TOOLBAR_H))
            .flex_shrink_0()
            .gap(px(10.))
            .pl(px(16.))
            .pr(px(8.))
            .border_b_1()
            .border_color(t.border2)
            .child(mark)
            .child(
                div()
                    .id("stack-title")
                    .role(gpui::Role::Heading)
                    .aria_level(2)
                    .aria_label(stack.title.clone())
                    .min_w(px(80.))
                    .flex_shrink_1()
                    .text_size(px(TEXT_L))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text1)
                    .child(truncated(stack.title.clone())),
            );
        if self.through.is_some() {
            bar = bar.child(self.text_button(
                "stack-full",
                "Show full stack",
                |this, _, cx| this.target_through(None, cx),
                cx,
            ));
        } else if width >= 780. {
            let mut facts = h_flex()
                .flex_shrink_0()
                .gap(px(7.))
                .text_size(px(TEXT_S))
                .text_color(t.text3);
            let mut first = true;
            let mut fact = |facts: gpui::Div, child: AnyElement| {
                let facts = if first {
                    facts
                } else {
                    facts.child(middot(cx))
                };
                first = false;
                facts.child(child)
            };
            if stack.pr_count > 0 {
                facts = fact(
                    facts,
                    div()
                        .tabular()
                        .child(counted(stack.pr_count as usize, "pull request"))
                        .into_any_element(),
                );
            }
            if stack.change_count > 0 {
                facts = fact(
                    facts,
                    div()
                        .tabular()
                        .child(counted(stack.change_count as usize, "change"))
                        .into_any_element(),
                );
            }
            facts = fact(
                facts,
                h_flex()
                    .gap(px(6.))
                    .child("into")
                    .child(trunk_label(
                        if stack.base.is_empty() {
                            snapshot.trunk_bookmark.clone()
                        } else {
                            stack.base.clone()
                        },
                        cx,
                    ))
                    .into_any_element(),
            );
            if let Some(linked) = stack.github_stack {
                // GitHub's own stack, and how much of the chain is in it.
                facts = fact(
                    facts,
                    div()
                        .tabular()
                        .child(if linked.linked == stack.pr_count {
                            format!("GitHub stack {}", linked.number)
                        } else {
                            format!(
                                "GitHub stack {}, {} of {} linked",
                                linked.number, linked.linked, stack.pr_count
                            )
                        })
                        .into_any_element(),
                );
            }
            if stack.submit_head.is_none() {
                facts = fact(facts, div().child("on GitHub only").into_any_element());
            }
            bar = bar.child(facts);
        }
        bar = bar.child(div().flex_1().min_w(px(8.)));
        if connected && stack.submit_head.is_some() && self.takeover_for.is_none() {
            let mut options = Vec::new();
            if stack.head_bookmark.is_some() && stack.pr_count > 0 {
                options.push(Segment::text(Mode::Land, "Land").with_icon(IconName::GitMerge));
            }
            options.push(
                Segment::text(
                    Mode::Publish,
                    if stack.pr_count > 0 {
                        "Update"
                    } else {
                        "Publish"
                    },
                )
                .with_icon(IconName::ArrowUp),
            );
            let view = cx.entity().downgrade();
            let (bookmark, submit) = (stack.head_bookmark.clone(), stack.submit_head.clone());
            bar = bar.child(segmented(
                "stack-mode",
                "Stack action",
                options,
                &self.mode,
                cx,
                move |mode, _, cx| {
                    let mode = *mode;
                    let (bookmark, submit) = (bookmark.clone(), submit.clone());
                    let _ = view.update(cx, |this, cx| {
                        if this.executing() {
                            return;
                        }
                        match (mode, bookmark, submit) {
                            (Mode::Land, Some(bookmark), _) => this.load_land_plan(bookmark, cx),
                            (Mode::Publish, _, Some(head)) => this.load_plan(head, cx),
                            _ => {}
                        }
                    });
                },
            ));
        }
        if let Some(head) = stack.head_change.clone() {
            let app = self.app.clone();
            bar = bar.child(
                btn("stack-workbench", "Workbench")
                    .ghost()
                    .icon(IconName::Workbench)
                    .tooltip("Open this stack on the workbench")
                    .on_click(move |_, _, cx| {
                        app.update(cx, |model, cx| model.jump_to_change(&head, cx))
                    }),
            );
        }
        if let (true, Some(head_change)) = (
            self.app
                .read(cx)
                .forge
                .status
                .as_ref()
                .is_some_and(|s| s.repo.is_some())
                && stack.submit_head.is_some(),
            stack.head_change.clone(),
        ) {
            let mut more = div().relative().child(
                btn("stack-more", "More")
                    .ghost()
                    .on(self.mode == Mode::Ship || self.more.is_open())
                    .expanded(self.more.is_open())
                    .tooltip("More stack actions")
                    .trailing(icon(IconName::ChevronDown, 12., t.text3))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.more.toggle(window, cx);
                        cx.notify();
                    })),
            );
            if self.more.is_open() {
                let trunk = snapshot.trunk_bookmark.clone();
                let mut ship = menu_row(
                    "stack-ship",
                    Some(IconName::ArrowUp),
                    format!("Ship directly to {trunk}"),
                    cx,
                );
                ship = if executing {
                    ship.opacity(0.5)
                } else {
                    ship.on_click(cx.listener(move |this, _, window, cx| {
                        this.more.close(window, cx);
                        this.load_ship_plan(head_change.clone(), cx)
                    }))
                };
                let mut menu = popover(cx).min_w(px(220.)).p(px(4.)).child(ship);
                if connected && !executing && !self.job_active(cx) {
                    for (id, target, label) in [
                        (
                            "stack-ready",
                            PrReadiness::ReadyForReview,
                            "Mark ready for review",
                        ),
                        ("stack-draft", PrReadiness::Draft, "Convert to draft"),
                    ] {
                        let plan = plan_readiness(stack, target);
                        if !plan.actions.is_empty() {
                            let text = format!("{label} ({})…", plan.actions.len());
                            menu = menu.child(menu_row(id, None, text, cx).on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.more.close(window, cx);
                                    this.confirm_readiness(plan.clone(), window, cx);
                                },
                            )));
                        }
                    }
                }
                more = more.child(popover_layer(
                    Anchor::TopRight,
                    30.,
                    self.more.panel(
                        "stack-more-menu",
                        gpui::Role::Menu,
                        "More stack actions",
                        menu,
                    ),
                    cx.listener(|this, _, window, cx| {
                        this.more.close(window, cx);
                        cx.notify();
                    }),
                ));
            }
            bar = bar.child(more);
        }
        bar.into_any_element()
    }

    fn render_detail(
        &mut self,
        stack: &PublishStack,
        snapshot: &RepoSnapshot,
        jobs: &[AutoLandStatus],
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let job = jobs.iter().find(|status| {
            status.live && Some(&status.record.state.head_bookmark) == stack.head_bookmark.as_ref()
        });
        // The live job's segments lead; else the plan on screen overlays
        // its own.
        let landing: Vec<LandSegment> = match (job, &self.land) {
            (Some(job), _) => job.record.state.segments.clone(),
            (None, Some(plan)) if self.land_for.as_ref() == stack.head_bookmark.as_ref() => {
                plan.segments.clone()
            }
            _ => Vec::new(),
        };
        // The stack's line, as the graph draws it.
        let hue = self
            .snapshot
            .as_deref()
            .zip(stack.head_change.as_deref())
            .and_then(|(snapshot, head)| crate::ui::line_of(snapshot, head, &t))
            .unwrap_or(t.accent);
        let settled = || Some(HashMap::new());
        let (notes, round) = if self.needs_connection(cx) || stack.submit_head.is_none() {
            (settled(), None)
        } else {
            match self.mode {
                Mode::Land => (
                    if let Some(job) = job {
                        Some(job_notes(&job.record.state.segments))
                    } else if self.land_outcome.is_some() {
                        settled()
                    } else if self.land_loading {
                        None
                    } else {
                        self.land.as_deref().map(land_notes).or_else(settled)
                    },
                    Some("This round"),
                ),
                Mode::Publish => (
                    if self.outcome.is_some() {
                        settled()
                    } else if self.plan_loading {
                        None
                    } else {
                        self.plan.as_deref().map(publish_notes).or_else(settled)
                    },
                    Some("This publish"),
                ),
                Mode::Ship => (
                    if self.ship_outcome.is_some() {
                        settled()
                    } else if self.ship_loading {
                        None
                    } else {
                        self.ship
                            .as_ref()
                            .map(|plan| {
                                ship_notes(
                                    plan,
                                    stack
                                        .segments
                                        .iter()
                                        .filter_map(|segment| segment.bookmark.as_deref()),
                                )
                            })
                            .or_else(settled)
                    },
                    Some("When shipped"),
                ),
            }
        };
        let retargets: HashMap<u64, String> = match (&self.land, self.mode) {
            (Some(plan), Mode::Land) => plan
                .actions
                .iter()
                .filter_map(|action| match action {
                    LandAction::RetargetOther {
                        number, to_base, ..
                    } => Some((*number, to_base.clone())),
                    _ => None,
                })
                .collect(),
            _ => HashMap::new(),
        };
        let columns = Columns {
            words: width >= 860.,
            round: round.filter(|_| width >= 620.),
        };
        let (head, rows) = self.render_line(
            Line {
                stack,
                snapshot,
                landing: &landing,
                notes: notes.as_ref(),
                retargets: &retargets,
                columns,
                hue,
            },
            cx,
        );
        let details = self.render_details(stack, job, width >= 840., cx);
        v_flex()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .child(self.render_header(stack, snapshot, width, hue, cx))
            .child(self.render_verdict(stack, snapshot, job, cx))
            .child(head)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .child(
                        // Block flow, so the plan's paragraphs wrap to the
                        // width they are given.
                        div()
                            .id("chain-scroll")
                            .flex_1()
                            .min_h_0()
                            .scroll_y()
                            .track_scroll(&self.chain_scroll)
                            .children(rows)
                            .children(details),
                    )
                    .child(scrollbar("chain-scrollbar", &self.chain_scroll)),
            )
            .into_any_element()
    }

    pub(super) fn render_stacks_page(
        &mut self,
        snapshot: &RepoSnapshot,
        jobs: &[AutoLandStatus],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // The room the detail has: the window, less the rail and the
        // stack browser.
        let width = f32::from(window.viewport_size().width) - crate::theme::RAIL_W - BROWSER_W;
        let detail = match (
            self.selected_stack().map(std::borrow::Cow::into_owned),
            self.finished(),
        ) {
            (Some(stack), _) => self.render_detail(&stack, snapshot, jobs, width, cx),
            (None, Some((action, failed))) => self.finished_stack(action, failed, cx),
            (None, None) => div()
                .flex_1()
                .min_w_0()
                .child(if self.stacks.is_empty() {
                    empty_state(
                        IconName::Stack,
                        "A clear path to shipped",
                        "Your next change starts on the workbench. Published stacks will appear \
                         here, ready to land.",
                        None,
                        cx,
                    )
                } else {
                    empty_state(
                        IconName::Stack,
                        "Choose a stack",
                        "Select a stack to see its pull requests and next steps.",
                        None,
                        cx,
                    )
                })
                .into_any_element(),
        };
        div()
            .flex()
            .flex_row()
            .flex_1()
            .min_h_0()
            .child(self.render_browser(cx))
            .child(detail)
            .into_any_element()
    }
}
