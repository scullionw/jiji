//! Taking over someone else's pull request, and giving it back: the
//! question asked on the pull request's row, the plan read for it, and
//! running it once it is confirmed. The verdict states the plan and holds
//! its button (`verdict.rs`); the plan section lists its steps and what
//! they mean (`plan.rs`).

use gpui::Context;
use jiji_forge::PrSummary;

use crate::views::publish::PublishView;

impl PublishView {
    /// The pull request of this stack that was taken over as `number`.
    fn taken_over_pr(&self, number: u64) -> Option<PrSummary> {
        self.stacks
            .iter()
            .flat_map(|stack| &stack.segments)
            .find(|segment| {
                segment
                    .taken_over
                    .as_ref()
                    .is_some_and(|taken| taken.number == number)
            })
            .and_then(|segment| segment.pr.clone())
    }

    /// Ask about taking over the pull request `number`. Its plan opens in
    /// the action column, and nothing runs until it is confirmed there.
    pub(in crate::views::publish) fn ask_take_over(&mut self, number: u64, cx: &mut Context<Self>) {
        self.ask(number, false, cx);
    }

    /// The same for giving back one that was taken over.
    pub(in crate::views::publish) fn ask_give_back(&mut self, number: u64, cx: &mut Context<Self>) {
        self.ask(number, true, cx);
    }

    fn ask(&mut self, number: u64, giving_back: bool, cx: &mut Context<Self>) {
        if self.executing() {
            return;
        }
        let Some(repo) = self.repo_path(cx) else {
            return;
        };
        self.takeover_seq += 1;
        let seq = self.takeover_seq;
        self.takeover_for = Some(number);
        self.takeover = None;
        self.takeover_outcome = None;
        self.takeover_error = None;
        self.takeover_loading = true;
        cx.notify();
        let pr = giving_back.then(|| self.taken_over_pr(number)).flatten();
        let planned = self.app.read(cx).bg(cx, move |host| {
            if giving_back {
                host.give_back_plan(&repo, number, pr.as_ref())
            } else {
                host.take_over_plan(&repo, number)
            }
        });
        cx.spawn(async move |this, cx| {
            let result = planned.await;
            let _ = this.update(cx, |this, cx| {
                if this.takeover_seq != seq {
                    return;
                }
                this.takeover_loading = false;
                match result {
                    Ok(plan) => this.takeover = Some(plan),
                    Err(error) => this.takeover_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Run the plan on the card. A take-over puts their pull request in a
    /// stack under its own branch's name, and that stack is shown next.
    pub(in crate::views::publish) fn confirm_take_over(&mut self, cx: &mut Context<Self>) {
        let (Some(plan), Some(repo)) = (self.takeover.clone(), self.repo_path(cx)) else {
            return;
        };
        if self.executing() || !plan.blockers.is_empty() {
            return;
        }
        self.taking_over = true;
        self.takeover_error = None;
        cx.notify();
        let confirmed = plan.clone();
        let ran = self
            .app
            .read(cx)
            .bg(cx, move |host| host.take_over(&repo, &confirmed));
        cx.spawn(async move |this, cx| {
            let result = ran.await;
            let _ = this.update(cx, |this, cx| {
                this.taking_over = false;
                match result {
                    Ok(outcome) => {
                        if !outcome.failed && !plan.giving_back {
                            this.follow = Some(plan.branch.clone());
                        }
                        this.takeover_outcome = Some(outcome);
                        // The stacks are read again for what GitHub has.
                        this.app.update(cx, |model, cx| model.refresh_forge_prs(cx));
                    }
                    Err(error) => this.takeover_error = Some(error.message),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Close the card: nothing was run, or what ran has been read.
    pub(in crate::views::publish) fn dismiss_take_over(&mut self, cx: &mut Context<Self>) {
        if self.taking_over {
            return;
        }
        self.takeover_seq += 1;
        self.takeover_for = None;
        self.takeover = None;
        self.takeover_outcome = None;
        self.takeover_error = None;
        self.takeover_loading = false;
        cx.notify();
    }
}
