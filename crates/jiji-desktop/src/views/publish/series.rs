//! One request per nonempty change. The disconnected preview is a local
//! list of proposed branches. It never fills the executable submit card.
use super::*;
use jiji_forge::StackSegment;
use std::collections::{BTreeMap, HashMap};

pub(super) struct Series {
    pub input: Entity<TextInput>,
    pub editing: Option<String>,
    pub error: Option<String>,
    pub preview_error: Option<String>,
    rows: Vec<StackSegment>,
}

impl Series {
    pub fn new(input: Entity<TextInput>) -> Self {
        Self {
            input,
            editing: None,
            error: None,
            preview_error: None,
            rows: vec![],
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new(self.input.clone());
    }
}

impl PublishView {
    pub(super) fn open_series(&mut self, change: String, cx: &mut Context<Self>) {
        let Some(key) = self
            .stacks
            .iter()
            .find(|s| {
                s.segments
                    .iter()
                    .any(|r| r.changes.iter().any(|n| n.id == change))
            })
            .map(|s| s.key.clone())
        else {
            self.stacks_error = Some(
                "That change is no longer on a local stack. Refresh before publishing.".into(),
            );
            cx.notify();
            return;
        };
        self.selected = Some(key);
        self.through = None;
        self.through_change = Some(change);
        self.submit_options = SubmitOptions::default();
        self.set_series(true, cx);
    }

    pub(super) fn set_series(&mut self, enabled: bool, cx: &mut Context<Self>) {
        if self.executing() {
            return;
        }
        let Some(head) = self.selected_stack().and_then(|s| s.submit_head.clone()) else {
            return;
        };
        self.page = Page::Stacks;
        self.series.reset();
        self.submit.clear();
        self.land.clear();
        self.ship.clear();
        self.land_bypass = false;
        self.land_method = None;
        self.takeover_for = None;
        self.takeover.clear();
        self.submit_options.per_change = enabled;
        self.submit_options.branch_names.clear();
        self.load_plan(head, cx);
        cx.notify();
    }

    pub(super) fn series_active(&self) -> bool {
        self.mode == Mode::Publish
            && self.submit_options.per_change
            && self.takeover_for.is_none()
            && self.submit.outcome.is_none()
    }

    fn branch_rows(
        &self,
        choices: &BTreeMap<String, String>,
        cx: &gpui::App,
    ) -> Result<Vec<StackSegment>, String> {
        let stack = self.selected_stack().ok_or("Select a local stack.")?;
        let snapshot = self.snapshot.as_deref().ok_or("Refresh the repository.")?;
        jiji_forge::submit::preview_series(
            &stack,
            snapshot,
            self.app.read(cx).forge.prs.as_deref(),
            choices,
        )
        .map_err(|e| e.to_string())
    }

    pub(super) fn refresh_series(&mut self, cx: &gpui::App) {
        self.series.reset();
        match self.branch_rows(&self.submit_options.branch_names, cx) {
            Ok(rows) => self.series.rows = rows,
            Err(error) => self.series.preview_error = Some(error),
        }
    }

    /// Keep the actual selection and all non-publish actions tied to the
    /// local stack. The line drawn for the plan alone has provisional refs.
    pub(super) fn series_layout(&self, stack: &PublishStack) -> Option<PublishStack> {
        if !self.series_active() || self.series.rows.is_empty() {
            return None;
        }
        let mut display = stack.clone();
        if let Some(plan) = &self.submit.plan {
            let by_id: HashMap<_, _> = stack
                .segments
                .iter()
                .flat_map(|s| &s.changes)
                .map(|n| (&n.id, n))
                .collect();
            display.segments = plan
                .segments
                .iter()
                .map(|r| StackSegment {
                    bookmark: Some(r.bookmark.clone()),
                    title: r.title.clone(),
                    base: r.base.clone(),
                    changes: r
                        .change_ids
                        .iter()
                        .filter_map(|id| by_id.get(id).copied().cloned())
                        .collect(),
                    pr: r.pr.clone(),
                    taken_over: r.taken_over.clone(),
                })
                .collect();
        } else {
            display.segments = self.series.rows.clone();
        }
        Some(display)
    }

    pub(super) fn edit_branch(
        &mut self,
        change: String,
        name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.series_active() || self.executing() {
            return;
        }
        self.series.editing = Some(change);
        self.series.error = None;
        self.series.input.update(cx, |input, cx| {
            input.set_text(name, cx);
            input.select_all_text(cx);
            input.focus(window, cx);
        });
        cx.notify();
    }

    pub(super) fn close_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.series.editing = None;
        self.series.error = None;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    pub(super) fn save_branch(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(change), Some(head)) = (self.series.editing.clone(), self.plan_head.clone())
        else {
            return;
        };
        if self.executing() || !self.series_active() {
            return;
        }
        let mut choices = self.submit_options.branch_names.clone();
        choices.insert(change, self.series.input.read(cx).text().trim().to_string());
        if let Err(error) = self.branch_rows(&choices, cx) {
            self.series.error = Some(error);
            cx.notify();
            return;
        }
        self.submit_options.branch_names = choices;
        self.close_branch(window, cx);
        self.load_plan(head, cx);
    }

    pub(super) fn series_bar(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = theme(cx);
        if let Some(id) = &self.series.editing {
            return v_flex()
                .flex_shrink_0()
                .p(px(12.))
                .gap(px(6.))
                .border_b_1()
                .border_color(t.border2)
                .child(
                    h_flex()
                        .gap(px(10.))
                        .text_size(px(TEXT_S))
                        .text_color(t.text2)
                        .child(format!("Branch for {id}"))
                        .child(field(&self.series.input, window, cx).flex_1().min_w_0())
                        .child(
                            btn("series-cancel", "Cancel")
                                .ghost()
                                .on_click(cx.listener(|this, _, w, cx| this.close_branch(w, cx))),
                        )
                        .child(
                            btn("series-apply", "Update preview")
                                .primary()
                                .on_click(cx.listener(|this, _, w, cx| this.save_branch(w, cx))),
                        ),
                )
                .when_some(self.series.error.clone(), |el, error| {
                    el.child(
                        div()
                            .id("series-error")
                            .alert(error.clone())
                            .text_size(px(TEXT_S))
                            .text_color(t.danger)
                            .child(error),
                    )
                })
                .into_any_element();
        }
        let error = self.series.preview_error.clone();
        let label = if self.connected(cx) {
            "One request per change. Edit new branches before publishing."
        } else {
            "Local preview · One request per change. Connect to verify branches."
        };
        self.notice(
            "series-status",
            error.clone().unwrap_or_else(|| label.to_owned()),
            error.is_some(),
            (!self.executing()).then(|| {
                (
                    "Group by bookmark",
                    Box::new(
                        |this: &mut PublishView, _: &mut Window, cx: &mut Context<PublishView>| {
                            this.set_series(false, cx)
                        },
                    ) as NoticeAction,
                )
            }),
            cx,
        )
    }
}
