//! The local hide archive is shared across workspaces and read on demand.
use super::{dialog, ConfirmPlan};
use crate::app::{app, Overlay};
use crate::logic::ops::{clock_time, day_label, now};
use crate::logic::text::{counted, short_id};
use crate::theme::{theme, TEXT_S};
use crate::ui::focus::{FocusRow, Trap};
use crate::ui::{btn, h_flex, plan_actions, truncated, v_flex, NodeExt as _};
use gpui::{div, prelude::*, px, AnyView, App, Context, ScrollHandle, Window};
use jiji_core::{backend::ArchiveAction, jj::hidden::HiddenEntry};
use std::path::Path;

pub fn build(kind: Overlay, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let app = app(cx);
        let model = app.read(cx);
        let action = model
            .ui()
            .selected_node
            .clone()
            .filter(|_| kind == Overlay::Hide)
            .map(|change| ArchiveAction::Hide {
                change,
                stack: false,
            });
        let mut panel = Panel {
            path: model.repo_path().unwrap_or_default(),
            op: model
                .snapshot()
                .and_then(|s| s.operations.first())
                .map(|o| o.id.clone())
                .unwrap_or_default(),
            trap: Trap::new(cx),
            scroll: ScrollHandle::new(),
            action: None,
            entries: Vec::new(),
            busy: false,
            error: None,
        };
        panel.trap.focus(window, cx);
        panel.load(action, cx);
        panel
    })
    .into()
}

struct Panel {
    path: String,
    op: String,
    trap: Trap,
    scroll: ScrollHandle,
    action: Option<ArchiveAction>,
    entries: Vec<HiddenEntry>,
    busy: bool,
    error: Option<String>,
}

impl Panel {
    fn load(&mut self, action: Option<ArchiveAction>, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.action = action;
        self.error = None;
        self.entries.clear();
        self.scroll.set_offset(gpui::Point::default());
        self.run(false, cx);
    }

    fn ready(&self) -> bool {
        self.action.is_some() && !self.busy && !self.entries.is_empty() && self.error.is_none()
    }

    fn run(&mut self, apply: bool, cx: &mut Context<Self>) {
        let app = app(cx);
        if (apply && !self.ready()) || app.read(cx).repo_path().as_ref() != Some(&self.path) {
            return;
        }
        self.busy = true;
        cx.notify();
        let (action, op, repo) = (self.action.clone(), self.op.clone(), self.path.clone());
        let job = app
            .read(cx)
            .bg(cx, move |host| -> crate::host::HostResult<_> {
                let _lock = apply.then(|| host.workflow_lock(&repo)).transpose()?;
                let path = Path::new(&repo);
                let entries = match &action {
                    None => host.backend().hidden(path)?,
                    Some(a) => vec![host.backend().archive_at_operation(path, a, &op, !apply)?],
                };
                let updated = apply.then(|| host.load_and_publish(&repo)).transpose()?;
                Ok((entries, updated))
            });
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let result = job.await;
            if this.upgrade().is_none() && apply {
                if let Err(err) = result {
                    app.update(cx, |m, cx| {
                        if m.repo_path().as_ref() == Some(&path) {
                            m.set_error(err.message, cx);
                        }
                    });
                }
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Err(err) => this.error = Some(err.message),
                    Ok((entries, None)) => this.entries = entries,
                    Ok((_, Some(snapshot))) => app.update(cx, |m, cx| {
                        if m.repo_path().as_ref() != Some(&path) {
                            return;
                        }
                        m.apply_snapshot(snapshot.clone(), cx);
                        // Recovery also restores Git refs, outside the jj operation.
                        m.dismiss_breadcrumb(cx);
                        m.close_overlay(cx);
                        if let Some(ArchiveAction::Unhide(id)) = &this.action {
                            let node = snapshot.nodes.iter().find(|n| id.starts_with(&n.change_id));
                            let target =
                                node.map_or_else(|| short_id(id, 8).into(), |n| n.id.clone());
                            m.reveal_change(target, cx);
                        }
                    }),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

impl Render for Panel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let title = match self.action {
            None => "Hidden changes",
            Some(ArchiveAction::Hide { .. }) => "Hide work",
            Some(ArchiveAction::Unhide(_)) => "Restore hidden work",
        };
        let mut bar = dialog::heading(title, cx);
        let mut body = v_flex().flex_shrink_0().gap(px(10.)).p(px(16.));
        if let Some(ArchiveAction::Hide { stack, ref change }) = self.action {
            let toggle = ArchiveAction::Hide {
                change: change.clone(),
                stack: !stack,
            };
            bar = bar.child(
                btn("stack", "Include mutable ancestors")
                    .small()
                    .selected(stack)
                    .disabled(self.busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.load(Some(toggle.clone()), cx);
                    })),
            );
            body = body.child("Hide these changes and their bookmarks locally. Descendants will be rebased. Restore this group from Operations → Hidden changes.");
        } else if self.action.is_some() {
            body = body.child("Restore these changes and their bookmarks together. Your working copy stays in place.");
        }
        if let Some(error) = &self.error {
            body = body.child(
                div()
                    .id("archive-error")
                    .alert(error.clone())
                    .text_color(t.danger)
                    .child(error.clone()),
            );
        } else if self.entries.is_empty() {
            body = body.child(if self.busy {
                "Checking the archive…"
            } else {
                "No hidden changes in this repository."
            });
        }
        let time = now();
        for (i, entry) in self.entries.iter().rev().enumerate() {
            let mut group = v_flex().flex_shrink_0().gap(px(5.));
            if self.action.is_none() {
                let id = entry.id.clone();
                let at = &entry.hidden_at;
                group = group.child(
                    h_flex()
                        .gap(px(8.))
                        .text_size(px(TEXT_S))
                        .text_color(t.text2)
                        .child(format!(
                            "{} {} · {}",
                            day_label(at, time),
                            clock_time(at, time),
                            counted(entry.changes.len(), "change")
                        ))
                        .child(div().flex_1())
                        .child(
                            btn(("preview", i), "Restore…")
                                .small()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.load(Some(ArchiveAction::Unhide(id.clone())), cx)
                                })),
                        ),
                );
            }
            for change in &entry.changes {
                let text = if change.description.is_empty() {
                    "No description"
                } else {
                    &change.description
                };
                group = group.child(
                    h_flex()
                        .gap(px(10.))
                        .child(
                            div()
                                .text_color(t.accent)
                                .font_family(t.mono.clone())
                                .child(short_id(&change.change_id, 8).to_owned()),
                        )
                        .child(div().min_w_0().flex_1().child(truncated(text.to_owned()))),
                );
            }
            if !entry.bookmarks.is_empty() {
                let names = entry
                    .bookmarks
                    .iter()
                    .map(|b| b.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                group = group.child(
                    div()
                        .text_size(px(TEXT_S))
                        .text_color(t.text2)
                        .child(format!("Bookmarks  {names}")),
                );
            }
            body = body.child(FocusRow::new(("entry", i), window, cx).row(
                group.id(("group", i)),
                &self.scroll,
                window,
                cx,
            ));
        }
        let mut panel = dialog::panel(bar, body, &self.scroll, window, cx)
            .aria_label(title)
            .key_context("PlanPanel")
            .on_action(cx.listener(|this, _: &ConfirmPlan, _, cx| this.run(true, cx)));
        if let Some(action) = &self.action {
            let restore = matches!(action, ArchiveAction::Unhide(_));
            let label = if restore { "Restore" } else { "Hide" };
            let back = btn("cancel", if restore { "Back" } else { "Cancel" })
                .disabled(self.busy)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if restore {
                        this.load(None, cx)
                    } else {
                        dialog::close(cx)
                    }
                }));
            let apply = btn("apply", label)
                .primary()
                .disabled(!self.ready())
                .on_click(cx.listener(|this, _, _, cx| this.run(true, cx)));
            panel = panel.child(
                plan_actions("⌘↵ to confirm", None, [back, apply], cx)
                    .mt_0()
                    .p(px(12.))
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(t.border2),
            );
        }
        dialog::show(panel, &self.trap, cx)
    }
}

#[gpui::test]
fn unhide_restores_the_group_without_switching_the_working_copy(cx: &mut gpui::TestAppContext) {
    use crate::app::UiIntent;
    use crate::testing::{install, jj_repo, press, scratch};
    use jiji_core::{JjBackend, RepoBackend as _};
    let dir = scratch("hide-panel");
    let backend = JjBackend::default();
    let repo = jj_repo(&dir, "work");
    let root = Path::new(&repo);
    let model = install(&dir, cx);
    let save = |file: &str, cx: &mut gpui::TestAppContext| {
        std::fs::write(root.join(file), file).unwrap();
        let snapshot = backend.refresh(root).unwrap();
        let change = snapshot.working_copy.clone();
        model.update(cx, |m, cx| m.plant_repo(snapshot, cx));
        change
    };
    let parent = save("base", cx);
    backend.create_bookmark(root, "main", &parent).unwrap();
    backend.new_change(root, &parent).unwrap();
    let tip = save("draft", cx);
    backend.create_bookmark(root, "topic", &tip).unwrap();
    save("draft", cx);
    model.read_with(cx, |m, _| m.host.open_repo(&repo).unwrap());
    let window = cx.add_window(crate::shell::Shell::new);
    let open = |kind, cx: &mut gpui::TestAppContext| {
        model.update(cx, |m, cx| m.send_intent(UiIntent::Show(kind), cx));
        cx.run_until_parked();
        window
            .read_with(cx, |shell, _| shell.overlay::<Panel>().unwrap())
            .unwrap()
    };
    let preview = open(Overlay::Hide, cx);
    preview.read_with(cx, |p, _| assert!(p.ready(), "{:?}", p.error));
    press(window.into(), "cmd-enter", cx);
    assert!(!root.join("draft").exists());
    let later = save("other", cx);
    let list = open(Overlay::Hidden, cx);
    list.update(cx, |p, cx| {
        p.load(Some(ArchiveAction::Unhide(p.entries[0].id.clone())), cx)
    });
    cx.run_until_parked();
    press(window.into(), "cmd-enter", cx);
    let restored = backend.open(root).unwrap();
    assert_eq!(restored.working_copy, later);
    assert!(restored
        .bookmarks
        .iter()
        .any(|b| b.name == "topic" && b.target == tip));
    assert!(root.join("other").exists());
    assert!(backend.hidden(root).unwrap().is_empty());
}
