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
use super::{Card, Mode, Page, PublishView};
use crate::host::{CommandError, Host, HostResult};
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
        self.through_change = None;
        self.plan_selected(stack, cx);
    }

    pub(super) fn target_through(&mut self, through: Option<String>, cx: &mut Context<Self>) {
        if self.executing() {
            return;
        }
        let previous_change = self.through_change.take();
        let previous = std::mem::replace(&mut self.through, through);
        if let Some(stack) = self.selected_stack().map(std::borrow::Cow::into_owned) {
            self.plan_selected(stack, cx);
        } else {
            self.through = previous;
            self.through_change = previous_change;
        }
    }

    pub(super) fn plan_selected(&mut self, stack: PublishStack, cx: &mut Context<Self>) {
        self.open_stack_plan(stack, false, cx);
    }

    pub(super) fn open_stack_plan(
        &mut self,
        stack: PublishStack,
        publish_only: bool,
        cx: &mut Context<Self>,
    ) {
        self.page = Page::Stacks;
        self.mode = Mode::Publish;
        self.submit.clear();
        self.land.clear();
        self.ship.clear();
        self.land_method = None;
        self.land_bypass = false;
        self.submit_options = SubmitOptions::default();
        self.series.reset();
        self.more.reset();
        // A question about a pull request belongs to the stack it was
        // asked on. What a take-over did stays on its card until it has
        // been read: the stacks are read again right after it, and the
        // selection moves with them.
        if self.takeover.outcome.is_none() {
            self.dismiss_take_over(cx);
        }
        if self.connected(cx) {
            let land = !publish_only && stack.segments.last().is_some_and(|top| top.pr.is_some());
            match (land, stack.head_bookmark, stack.submit_head) {
                (true, Some(bookmark), Some(_)) => self.load_land_plan(bookmark, cx),
                (_, _, Some(head)) => self.load_plan(head, cx),
                _ => {}
            }
        }
        cx.notify();
    }

    /// A late answer belongs only to the selection and options that asked for it.
    fn load_card<P: 'static, O: 'static>(
        &mut self,
        card: fn(&mut Self) -> &mut Card<P, O>,
        planned: gpui::Task<HostResult<P>>,
        cx: &mut Context<Self>,
    ) {
        let state = card(self);
        state.clear();
        state.loading = true;
        let seq = state.seq;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = planned.await;
            let _ = this.update(cx, |this, cx| {
                let state = card(this);
                if state.seq != seq {
                    return;
                }
                state.loading = false;
                match result {
                    Ok(plan) => state.plan = Some(plan),
                    Err(error) => state.error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn load_plan(&mut self, head: SubmitHead, cx: &mut Context<Self>) {
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        self.mode = Mode::Publish;
        self.plan_head = Some(head.clone());
        self.series.editing = None;
        if self.submit_options.per_change {
            self.refresh_series(cx);
        }
        if !self.connected(cx) || self.series.preview_error.is_some() {
            self.submit.clear();
            cx.notify();
            return;
        }
        // What this card was told wins; untouched, the setting decides.
        let options = self
            .submit_options
            .clone()
            .under_setting(self.app.read(cx).link_new_stacks());
        let planned = self.app.read(cx).bg(cx, move |host| {
            host.submit_plan(&repo, &head, Some(options))
        });
        self.load_card(|view| &mut view.submit, planned, cx);
    }

    /// The write belongs to the repository even if its card goes away.
    fn run_card<P: 'static, O: Send + 'static>(
        &mut self,
        card: fn(&mut Self) -> &mut Card<P, O>,
        run: impl FnOnce(&Host, &str) -> HostResult<O> + Send + 'static,
        failed: fn(&O) -> bool,
        follow: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(path) = self.repo_path(cx) else {
            return;
        };
        let app = self.app.clone();
        let ran = app.read(cx).bg(cx, {
            let path = path.clone();
            move |host| run(host, &path)
        });
        let seq = card(self).seq;
        card(self).running = true;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let result = ran.await;
            let interrupted = result.as_ref().is_ok_and(failed);
            let error = if interrupted {
                Some(CommandError::new(
                    "stack_failed",
                    "A stack step failed. Check the stack in Publish before retrying.",
                ))
            } else {
                result.as_ref().err().cloned()
            };
            let shown = this
                .update(cx, |this, cx| {
                    if this.repo_path(cx).as_ref() != Some(&path) || card(this).seq != seq {
                        return false;
                    }
                    let state = card(this);
                    state.running = false;
                    match result {
                        Ok(outcome) => {
                            state.outcome = Some(outcome);
                            if !interrupted && follow.is_some() {
                                this.follow = follow;
                            }
                        }
                        Err(error) => {
                            state.plan = None;
                            state.error = Some(error.message);
                        }
                    }
                    cx.notify();
                    true
                })
                .unwrap_or(false);
            app.update(cx, |m, cx| {
                if let Some(snapshot) = m.host.snapshot_for(&path) {
                    m.apply_snapshot(snapshot, cx);
                }
                if m.repo_path().as_ref() == Some(&path) {
                    m.refresh_forge_prs(cx);
                }
                if !shown && error.is_some() {
                    m.set_error_for(&path, error, cx);
                }
            });
        })
        .detach();
    }

    pub(super) fn refresh_prs(&mut self, cx: &mut Context<Self>) {
        self.app.update(cx, |model, cx| model.refresh_forge_prs(cx));
    }

    pub(super) fn publish(&mut self, cx: &mut Context<Self>) {
        if self.series.editing.is_some() || !self.connected(cx) {
            return;
        }
        let (Some(plan), Some(head)) = (self.submit.plan.clone(), self.plan_head.clone()) else {
            return;
        };
        if self.executing() || !plan.blockers.is_empty() {
            return;
        }
        self.run_card(
            |v| &mut v.submit,
            move |host, path| host.submit_stack(path, &head, &plan),
            |o| o.failed,
            None,
            cx,
        );
    }

    pub(super) fn load_land_plan(&mut self, head_bookmark: String, cx: &mut Context<Self>) {
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        self.series.editing = None;
        self.mode = Mode::Land;
        self.land_for = Some(head_bookmark.clone());
        let options = self.land_options();
        let planned = self.app.read(cx).bg(cx, move |host| {
            host.land_plan(&repo, &head_bookmark, Some(options))
        });
        self.load_card(|view| &mut view.land, planned, cx);
    }

    pub(super) fn replan_land(&mut self, cx: &mut Context<Self>) {
        if let (Some(head), false) = (self.land_for.clone(), self.land.running) {
            self.load_land_plan(head, cx);
        }
    }

    pub(super) fn land_stack(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.land.plan.clone() else {
            return;
        };
        if self.executing() || !plan.blockers.is_empty() {
            return;
        }
        self.run_card(
            |v| &mut v.land,
            move |host, path| host.land_stack(path, &plan.head_bookmark, &plan),
            |o| o.failed,
            None,
            cx,
        );
    }

    pub(super) fn load_ship_plan(&mut self, head_change: String, cx: &mut Context<Self>) {
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        self.series.editing = None;
        self.mode = Mode::Ship;
        self.more.reset();
        let planned = self
            .app
            .read(cx)
            .bg(cx, move |host| host.ship_plan(&repo, &head_change));
        self.load_card(|view| &mut view.ship, planned, cx);
    }

    pub(super) fn ship_stack(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = self.ship.plan.clone() else {
            return;
        };
        if self.executing() || !plan.blockers.is_empty() || plan.actions.is_empty() {
            return;
        }
        self.run_card(
            |v| &mut v.ship,
            move |host, path| host.ship_stack(path, &plan),
            |o| o.failed,
            None,
            cx,
        );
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
        let Some(prs) = model.forge.prs.as_ref() else {
            return;
        };
        if let Err(err) = plan.check_heads(&repo, prs) {
            self.app
                .update(cx, |m, cx| m.set_error_for(&path, Some(err.into()), cx));
            return;
        }
        let service = repo.provider.name();
        let (action, title) = match plan.target {
            PrReadiness::ReadyForReview => {
                ("Mark ready", format!("Mark ready for review on {service}?"))
            }
            PrReadiness::Draft => (
                "Convert to draft",
                format!("Convert to draft on {service}?"),
            ),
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
            &title,
            Some(&detail),
            &[action, "Cancel"],
            cx,
        );
        cx.notify();
        let app = self.app.clone();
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
            app.update(cx, |m, cx| {
                if let Err(err) = result {
                    m.set_error_for(&path, Some(err), cx);
                }
                if m.repo_path().as_ref() == Some(&path) {
                    m.refresh_forge_prs(cx);
                }
            });
            let _ = this.update(cx, |this, cx| {
                this.changing_readiness = false;
                if this.repo_path(cx).as_ref() == Some(&path) {
                    this.replan_selected(cx);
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
        if self.through.is_some() || self.through_change.is_some() {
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
                facts = fact(
                    facts,
                    div()
                        .child(format!("on {} only", self.provider(cx).name()))
                        .into_any_element(),
                );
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
                        app.update(cx, |model, cx| model.reveal_change(head.clone(), cx))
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
                if !executing && !self.job_active(cx) {
                    let enabled = self.submit_options.per_change && self.mode == Mode::Publish;
                    let label = if enabled {
                        "Group by bookmark"
                    } else {
                        "One request per change"
                    };
                    menu = menu.child(
                        menu_row("stack-series", Some(IconName::Publish), label, cx).on_click(
                            cx.listener(move |this, _, window, cx| {
                                this.more.close(window, cx);
                                this.set_series(!enabled, cx);
                            }),
                        ),
                    );
                }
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
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let job = jobs.iter().find(|status| {
            status.live && Some(&status.record.state.head_bookmark) == stack.head_bookmark.as_ref()
        });
        // The live job's segments lead; else the plan on screen overlays
        // its own.
        let landing: Vec<LandSegment> = match (job, &self.land.plan) {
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
                    } else if self.land.outcome.is_some() {
                        settled()
                    } else if self.land.loading {
                        None
                    } else {
                        self.land.plan.as_deref().map(land_notes).or_else(settled)
                    },
                    Some("This round"),
                ),
                Mode::Publish => (
                    if self.submit.outcome.is_some() {
                        settled()
                    } else if self.submit.loading {
                        None
                    } else {
                        self.submit
                            .plan
                            .as_deref()
                            .map(publish_notes)
                            .or_else(settled)
                    },
                    Some("This publish"),
                ),
                Mode::Ship => (
                    if self.ship.outcome.is_some() {
                        settled()
                    } else if self.ship.loading {
                        None
                    } else {
                        self.ship
                            .plan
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
        let retargets: HashMap<u64, String> = match (&self.land.plan, self.mode) {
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
        let projected = self.series_layout(stack);
        let (head, rows) = self.render_line(
            Line {
                stack: projected.as_ref().unwrap_or(stack),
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
            .when(self.series.editing.is_none(), |el| {
                el.child(self.render_verdict(stack, snapshot, job, cx))
            })
            .when(self.series_active(), |el| {
                el.child(self.series_bar(window, cx))
            })
            .child(head)
            .child(self.chain_body(div().children(rows).children(details)))
            .into_any_element()
    }

    fn chain_body(&self, content: gpui::Div) -> impl IntoElement {
        v_flex()
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                // Block flow lets plan paragraphs wrap to the available width.
                content
                    .id("chain-scroll")
                    .flex_1()
                    .min_h_0()
                    .scroll_y()
                    .track_scroll(&self.chain_scroll),
            )
            .child(scrollbar("chain-scrollbar", &self.chain_scroll))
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
            (Some(stack), _) => self.render_detail(&stack, snapshot, jobs, width, window, cx),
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
