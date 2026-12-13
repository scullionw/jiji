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
        let app = app(window, cx);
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
            owner: app.clone(),
            path: model.repo_path().unwrap_or_default(),
            op: String::new(),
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
    owner: gpui::Entity<crate::app::AppModel>,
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
        let app = self.owner.clone();
        if (apply && !self.ready()) || app.read(cx).repo_path().as_ref() != Some(&self.path) {
            return;
        }
        self.busy = true;
        cx.notify();
        let repo = self.path.clone();
        let action = self.action.clone();
        let mut op = self.op.clone();
        let restore = match &action {
            Some(ArchiveAction::Unhide(id)) => Some(id.clone()),
            _ => None,
        };
        let started = std::time::Instant::now();
        let job = app
            .read(cx)
            .bg(cx, move |host| -> crate::host::HostResult<_> {
                let _lock = apply.then(|| host.workflow_lock(&repo)).transpose()?;
                let path = Path::new(&repo);
                let entries = match action {
                    None => host.backend_for(path).hidden(path)?,
                    Some(action) => {
                        if !apply {
                            op = host
                                .load_and_publish(&repo)?
                                .operations
                                .first()
                                .map(|o| o.id.clone())
                                .unwrap_or_default();
                        }
                        vec![host
                            .backend_for(path)
                            .archive_at_operation(path, &action, &op, !apply)?]
                    }
                };
                // A failed refresh does not undo the archive write.
                let updated = apply.then(|| host.load_and_publish(&repo));
                Ok((entries, op, updated))
            });
        let path = self.path.clone();
        cx.spawn(async move |this, cx| {
            let result = job.await;
            let mounted = this.upgrade().is_some();
            match result {
                Ok((_, _, Some(updated))) => app.update(cx, |m, cx| {
                    // The archive also changes Git refs outside jj's Undo.
                    if let Some(tab) = m.tab_for_path(&path) {
                        tab.ui.last_mutation.take_if(|b| b.at <= started);
                        cx.notify();
                    }
                    let active = m.repo_path().as_ref() == Some(&path);
                    if active
                        && mounted
                        && matches!(m.overlay, Some(Overlay::Hide | Overlay::Hidden))
                    {
                        m.close_overlay(cx);
                    }
                    match updated {
                        Err(err) => m.set_error_for(&path, Some(err), cx),
                        Ok(snapshot) => {
                            m.apply_snapshot(snapshot.clone(), cx);
                            if let Some(id) = restore.filter(|_| active) {
                                let node =
                                    snapshot.nodes.iter().find(|n| id.starts_with(&n.change_id));
                                let target =
                                    node.map_or_else(|| short_id(&id, 8).into(), |n| n.id.clone());
                                m.reveal_change(target, cx);
                            }
                        }
                    }
                }),
                Err(err) if apply && !mounted => {
                    app.update(cx, |m, cx| m.set_error_for(&path, Some(err), cx))
                }
                preview => {
                    let _ = this.update(cx, |this, cx| {
                        this.busy = false;
                        match preview {
                            Err(err) => this.error = Some(err.message),
                            Ok((entries, op, _)) => {
                                this.op = op;
                                this.entries = entries;
                            }
                        }
                        cx.notify();
                    });
                }
            }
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
            body = body
                .child(
                    div()
                        .id("archive-error")
                        .alert(error.clone())
                        .text_color(t.danger)
                        .child(error.clone()),
                )
                .child(
                    btn("retry", "Refresh preview")
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.load(this.action.clone(), cx))),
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
                        dialog::dismiss(&this.owner, cx)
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
    // A stale confirmation must refuse, but a new preview can proceed.
    backend.create_bookmark(root, "kept", &parent).unwrap();
    press(window.into(), "cmd-enter", cx);
    assert!(root.join("draft").exists());
    preview.update(cx, |p, cx| {
        assert!(p.error.is_some());
        p.load(p.action.clone(), cx);
    });
    cx.run_until_parked();
    press(window.into(), "cmd-enter", cx);
    assert!(!root.join("draft").exists());
    let later = save("other", cx);
    model.update(cx, |m, cx| {
        m.mutate_quiet(cx, |b, path| b.delete_bookmark(path, "kept"))
    });
    cx.run_until_parked();
    model.read_with(cx, |m, _| assert!(m.ui().last_mutation.is_some()));
    let list = open(Overlay::Hidden, cx);
    list.update(cx, |p, cx| {
        p.load(Some(ArchiveAction::Unhide(p.entries[0].id.clone())), cx)
    });
    cx.run_until_parked();
    // The restore finishes after the overlay has gone away.
    list.update(cx, |p, cx| p.run(true, cx));
    drop(list);
    model.update(cx, |m, cx| m.close_overlay(cx));
    cx.run_until_parked();
    model.read_with(cx, |m, _| {
        assert!(m.ui().last_mutation.is_none());
        assert_eq!(m.ui().selected_node.as_ref(), Some(&tip));
    });
    let restored = backend.open(root).unwrap();
    assert_eq!(restored.working_copy, later);
    assert!(restored
        .bookmarks
        .iter()
        .any(|b| b.name == "topic" && b.target == tip));
    assert!(root.join("other").exists());
    assert!(backend.hidden(root).unwrap().is_empty());
}
