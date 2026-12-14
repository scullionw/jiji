//! An explicit stack check, independent of the normal graph and file list.
//! Keep the results compact. Each row opens the full review on demand.

use super::*;
use crate::logic::text::counted;
use jiji_core::review::{Progress, ReviewStore, HUMAN};
use std::sync::atomic::{AtomicBool, Ordering};

pub(super) struct Stack {
    stop: Arc<AtomicBool>,
    rows: Vec<Result<Progress, String>>,
    reviewed: usize,
    files: usize,
    errors: usize,
    pub(super) current: usize,
    scroll: UniformListScrollHandle,
}

impl Drop for Stack {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl Stack {
    fn new(current: usize, count: usize) -> Self {
        let scroll = UniformListScrollHandle::new();
        scroll.scroll_to_item(current, ScrollStrategy::Nearest);
        Self {
            stop: Default::default(),
            rows: Vec::with_capacity(count),
            reviewed: 0,
            files: 0,
            errors: 0,
            current,
            scroll,
        }
    }

    pub(super) fn ready(&self) -> bool {
        matches!(self.rows.get(self.current), Some(Ok(_)))
    }

    fn add(&mut self, result: Result<Progress, String>) {
        match &result {
            Ok(r) => {
                self.reviewed += r.reviewed;
                self.files += r.files;
            }
            Err(_) => self.errors += 1,
        }
        self.rows.push(result);
    }

    fn summary(&self, total: usize) -> String {
        if self.rows.len() < total {
            format!("Checking {}/{} changes…", self.rows.len() + 1, total)
        } else if self.errors > 0 {
            format!(
                "Incomplete · {} unavailable",
                counted(self.errors, "change")
            )
        } else {
            format!(
                "{}/{} files reviewed across {}",
                self.reviewed,
                self.files,
                counted(total, "change")
            )
        }
    }
}

fn detail(r: &Progress) -> String {
    let mut pieces = vec![format!("{}/{} reviewed", r.reviewed, r.files)];
    for (count, name) in [
        (r.outdated, "changed"),
        (r.missing, "missing"),
        (
            r.open_notes,
            if r.open_notes == 1 {
                "open note"
            } else {
                "open notes"
            },
        ),
        (r.stale_notes, "stale"),
    ] {
        if count > 0 {
            pieces.push(format!("{count} {name}"));
        }
    }
    pieces.join(" · ")
}

impl Overview {
    pub(super) fn review_stack(&mut self, cx: &mut Context<Self>) {
        let Some((p, lane, _, depth)) = self.selected() else {
            return;
        };
        let path = p.path.clone();
        let op = p.operation.clone();
        let changes = lane.changes.clone();
        let model = self.owner.read(cx);
        let host = model.host.clone();
        let store = ReviewStore::new(model.review_dir(&path));
        let stack = Stack::new(depth, changes.len());
        let stop = stack.stop.clone();
        self.reviews = Some(stack);
        cx.notify();
        cx.spawn(async move |this, cx| {
            for change in changes {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                let host = host.clone();
                let store = store.clone();
                let path = path.clone();
                let op = op.clone();
                let flag = stop.clone();
                let result = cx
                    .background_spawn(async move {
                        change.read_review(
                            host.backend_for(&path),
                            Path::new(&path),
                            &op,
                            &store,
                            HUMAN,
                            &flag,
                        )
                    })
                    .await;
                let row = match result {
                    Ok(Some(review)) => Ok(review),
                    Ok(None) => break,
                    Err(error) => Err(error.to_string()),
                };
                if this
                    .update(cx, |this, cx| {
                        if let Some(stack) = &mut this.reviews {
                            if Arc::ptr_eq(&stop, &stack.stop) {
                                stack.add(row);
                                cx.notify();
                            }
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
    }

    pub(super) fn step_review(&mut self, down: bool, cx: &mut Context<Self>) {
        let Some(last) = self
            .selected()
            .map(|(_, lane, _, _)| lane.changes.len().saturating_sub(1))
        else {
            return;
        };
        if let Some(stack) = &mut self.reviews {
            stack.current = if down {
                (stack.current + 1).min(last)
            } else {
                stack.current.saturating_sub(1)
            };
            stack
                .scroll
                .scroll_to_item(stack.current, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    pub(super) fn open_review(&self, index: usize, cx: &mut Context<Self>) {
        let Some(Ok(progress)) = self.reviews.as_ref().and_then(|s| s.rows.get(index)) else {
            return;
        };
        self.open_at(
            index,
            progress.commit_id.clone(),
            Some(UiIntent::OpenReview(progress.next_path.clone())),
            cx,
        );
    }

    fn review_row(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some((_, lane, _, _)) = self.selected() else {
            return div().into_any_element();
        };
        let change = &lane.changes[index];
        let t = theme(cx);
        let title = format!(
            "{}  {}",
            change.id,
            if change.title.is_empty() {
                "No description"
            } else {
                &change.title
            }
        );
        let active = self.reviews.as_ref().is_some_and(|s| s.current == index);
        let mut row = h_flex()
            .when(active, |row| row.bg(t.accent_dim))
            .h(px(59.))
            .w_full()
            .px(px(12.))
            .gap(px(8.))
            .border_b_1()
            .border_color(t.border2);
        let (description, color) = match self.reviews.as_ref().and_then(|s| s.rows.get(index)) {
            Some(Ok(progress)) => {
                let hint = progress
                    .next_path
                    .as_ref()
                    .map(|p| format!("Open the review at {p}"))
                    .unwrap_or_else(|| "Open the local review".into());
                row = row.child(
                    btn(
                        SharedString::from(format!("overview-review-{index}")),
                        "Open",
                    )
                    .small()
                    .tooltip(hint)
                    .on_click(cx.listener(move |this, _, _, cx| this.open_review(index, cx))),
                );
                (detail(progress), t.text2)
            }
            Some(Err(message)) => (message.clone(), t.danger),
            None => ("Waiting…".into(), t.text2),
        };
        row.id(("overview-review-row", index))
            .role(Role::Group)
            .aria_label(format!("{title}, {description}"))
            .tooltip(crate::ui::tooltip(format!("{title}\n{description}")))
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap(px(4.))
                    .child(truncated(title))
                    .child(
                        div()
                            .text_color(color)
                            .text_size(px(TEXT_XS))
                            .child(truncated(description)),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn review_details(
        &self,
        stack: &Stack,
        lane: &Lane,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let summary = stack.summary(lane.changes.len());
        let bar = v_flex()
            .p(px(12.))
            .gap(px(6.))
            .border_b_1()
            .border_color(t.border2)
            .child(h_flex().gap(px(8.)).child(
                div().flex_1().min_w_0().font_weight(FontWeight::SEMIBOLD)
                    .child(truncated(lane.title.clone())),
            ).child(
                btn("overview-back-files", "Back to files").small()
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.reviews = None;
                        cx.notify();
                    })),
            ))
            .child(div().id("overview-progress").status(summary.clone()).child(wrapped(summary)))
            .child(div().text_size(px(TEXT_XS)).text_color(t.text2)
                .child(wrapped("Local review at the recorded revisions. Open starts at the next unreviewed file.")));
        let list = vertical_only(gpui::uniform_list(
            "overview-review-list",
            lane.changes.len(),
            cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                range.map(|i| this.review_row(i, cx)).collect::<Vec<_>>()
            }),
        ))
        .track_scroll(&stack.scroll)
        .size_full();
        v_flex()
            .size_full()
            .min_h_0()
            .child(bar)
            .child(
                div()
                    .relative()
                    .min_h_0()
                    .flex_1()
                    .child(list)
                    .child(scrollbar(
                        "overview-review-scroll",
                        &stack.scroll.0.borrow().base_handle,
                    )),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{install, jj_repo, press, scratch};
    use crate::views::workbench::WorkbenchView;
    use jiji_core::review::{Action, Actor, Edit};
    use jiji_core::RepoBackend as _;
    use std::fs;

    #[gpui::test]
    fn a_stack_check_can_be_cancelled_and_opens_the_first_unreviewed_file(
        cx: &mut gpui::TestAppContext,
    ) {
        let dir = scratch("overview-review");
        let repo = jj_repo(&dir, "review");
        let root = Path::new(&repo);
        let backend = jiji_core::JjBackend::default();
        let model = install(&dir, cx);
        for i in 0..140 {
            fs::write(root.join(format!("f{i:03}")), "new\n").unwrap();
        }
        fs::write(root.join("z-last"), "more\n".repeat(80)).unwrap();
        let parent = backend.refresh(root).unwrap().working_copy;
        let store = model.read_with(cx, |m, _| ReviewStore::new(m.review_dir(&repo)));
        let doc = backend
            .review_reader(root, "@")
            .unwrap()
            .review_document(&AtomicBool::new(false))
            .unwrap()
            .unwrap();
        let status = store.status(&doc).unwrap();
        let decisions = status
            .files
            .iter()
            .take(140)
            .enumerate()
            .map(|(i, file)| Edit {
                commit_id: status.commit_id.clone(),
                version: i as u64,
                actor: Actor::Human,
                action: Action::Mark {
                    path: file.path.clone(),
                    hunk: None,
                    reviewed: true,
                },
            });
        store
            .edit_many(&backend, "@", &doc, decisions, false)
            .unwrap();
        backend.new_change(root, &parent).unwrap();
        fs::write(root.join("at-tip"), "tip\n").unwrap();
        let snap = backend.refresh(root).unwrap();
        model.update(cx, |m, cx| m.plant_repo(snap, cx));
        let window = cx.add_window(Shell::new);
        cx.run_until_parked();
        press(window.into(), "cmd-shift-o", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Overview>())
            .unwrap()
            .unwrap();
        panel.update(cx, |view, cx| {
            assert!(view.reviews.is_none());
            view.review_stack(cx);
            let cancelled = view.reviews.as_ref().unwrap().stop.clone();
            view.select(0, cx);
            assert!(cancelled.load(Ordering::Relaxed));
            view.review_stack(cx);
        });
        cx.run_until_parked();
        panel.read_with(cx, |view, _| {
            let stack = view.reviews.as_ref().unwrap();
            assert_eq!(stack.rows.len(), 2, "{:?}", stack.rows);
            assert_eq!(stack.summary(2), "140/142 files reviewed across 2 changes");
            let progress = stack.rows[1].as_ref().unwrap();
            assert_eq!(progress.commit_id, status.commit_id);
            assert_eq!(progress.next_path.as_deref(), Some("z-last"));
        });
        press(window.into(), "escape", cx);
        assert!(panel.read_with(cx, |view, _| view.reviews.is_none()));
        press(window.into(), "cmd-shift-r down", cx);
        panel.read_with(cx, |view, _| {
            let stack = view.reviews.as_ref().unwrap();
            assert_eq!(stack.current, 1);
            assert!(stack.ready());
        });
        press(window.into(), "enter", cx);
        let view = window
            .update(cx, |shell, _, _| shell.section::<WorkbenchView>())
            .unwrap()
            .unwrap();
        view.read_with(cx, |v, cx| {
            assert_eq!(
                v.visible_path(&repo, &parent, cx).as_deref(),
                Some("z-last")
            );
        });
        let mut visual = gpui::VisualTestContext::from_window(window.into(), cx);
        assert!(visual.debug_bounds("local-review").is_some());
    }
}
