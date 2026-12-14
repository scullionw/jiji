//! A review checkout has two separate network steps. Only after seeing the
//! project, ref and full commit ID can a visitor create a workspace.
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

use super::dialog;
use crate::app::app;
use crate::theme::{theme, TEXT_S};
use crate::ui::focus::Trap;
use crate::ui::{btn, h_flex, input::field, selectable, v_flex, wrapped, InputEvent, TextInput};
use gpui::{
    div, prelude::*, px, AnyView, App, Context, Entity, ScrollHandle, SharedString, Window,
};
use jiji_core::request::Preview;

struct Import {
    owner: gpui::Entity<crate::app::AppModel>,
    root: String,
    remotes: Vec<String>,
    request: Entity<TextInput>,
    remote: Entity<TextInput>,
    name: Entity<TextInput>,
    folder: Entity<TextInput>,
    plan: Option<Preview>,
    error: Option<String>,
    active: Option<Arc<AtomicBool>>,
    trap: Trap,
    scroll: ScrollHandle,
}

impl Drop for Import {
    fn drop(&mut self) {
        if let Some(cancel) = &self.active {
            cancel.store(true, Ordering::Release);
        }
    }
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Import>| {
        let model = app(window, cx);
        let seed = model.update(cx, |m, _| std::mem::take(&mut m.request_seed));
        let mut input = |name: &'static str, hint: &'static str| {
            cx.new(|cx| TextInput::new(window, cx).label(name).placeholder(hint))
        };
        let request = input(
            "Pull or merge request",
            "Paste a link, #123 for a PR or !123 for an MR",
        );
        let remote = input("Remote", "Auto");
        let name = input("Workspace name", "pr-123");
        let folder = input("New workspace folder", "Absolute path to a new folder");
        request.update(cx, |field, cx| {
            field.set_text(seed, cx);
            field.focus(window, cx);
        });
        for (input, resets) in [
            (&request, true),
            (&remote, true),
            (&name, false),
            (&folder, false),
        ] {
            cx.subscribe_in(input, window, move |this, _, event, _, cx| match event {
                InputEvent::Submit if resets => this.preview(cx),
                InputEvent::Submit => this.create(cx),
                InputEvent::Cancel => dialog::dismiss(&this.owner, cx),
                InputEvent::Change => {
                    if resets {
                        this.plan = None;
                    }
                    this.error = None;
                    cx.notify();
                }
                _ => {}
            })
            .detach();
        }
        let m = model.read(cx);
        let remotes = m
            .snapshot()
            .iter()
            .flat_map(|s| s.git_remotes.iter().map(|r| r.name.clone()))
            .collect();
        Import {
            owner: app(window, cx),
            root: m.repo_path().unwrap_or_default(),
            remotes,
            request,
            remote,
            name,
            folder,
            plan: None,
            error: None,
            active: None,
            trap: Trap::new(cx),
            scroll: ScrollHandle::new(),
        }
    })
    .into()
}

impl Import {
    fn busy(&mut self, cancel: Option<Arc<AtomicBool>>, cx: &mut Context<Self>) {
        let busy = cancel.is_some();
        self.active = cancel;
        self.error = None;
        for field in [&self.request, &self.remote, &self.name, &self.folder] {
            field.update(cx, |input, cx| input.set_disabled(busy, cx));
        }
        cx.notify();
    }
    fn preview(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        let root = PathBuf::from(&self.root);
        let url = self.request.read(cx).text().to_owned();
        let remote = self.remote.read(cx).text().trim().to_owned();
        let cancel = Arc::new(AtomicBool::new(false));
        self.plan = None;
        self.busy(Some(cancel.clone()), cx);
        let task = self.owner.read(cx).bg(cx, move |host| {
            host.backend_for(&root).preview_request(
                &root,
                &url,
                (!remote.is_empty()).then_some(remote.as_str()),
                !host.forge.api.offline(),
                &cancel,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy(None, cx);
                match result {
                    Err(e) => this.error = Some(e.to_string()),
                    Ok(plan) => {
                        this.name.update(cx, |input, cx| {
                            input.set_text(plan.suggested_name.clone(), cx)
                        });
                        this.folder.update(cx, |input, cx| {
                            input.set_text(plan.destination.to_string_lossy().into_owned(), cx)
                        });
                        this.plan = Some(plan);
                    }
                }
            });
        })
        .detach();
    }

    fn create(&mut self, cx: &mut Context<Self>) {
        if self.active.is_some() {
            return;
        }
        let Some(plan) = self.plan.clone() else {
            return;
        };
        let model = self.owner.clone();
        let name = self.name.read(cx).text().trim().to_owned();
        let folder = self.folder.read(cx).text().trim().to_owned();
        if model.read(cx).repo_path().as_ref() != Some(&self.root)
            || model.read(cx).is_demo(&folder)
        {
            self.error = Some(
                "Check that the repository is still open and choose a permanent destination."
                    .into(),
            );
            cx.notify();
            return;
        }
        let network = !model.read(cx).host.forge.api.offline();
        let cancel = Arc::new(AtomicBool::new(false));
        self.busy(Some(cancel.clone()), cx);
        let head = plan.head.clone();
        let dest = PathBuf::from(&folder);
        let task = model.update(cx, |m, cx| {
            m.mutate(cx, move |backend, path| {
                backend.checkout_request(path, &plan, &name, &dest, network, &cancel)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy(None, cx);
                match result {
                    Ok(_) => this.open(&folder, head, cx),
                    Err(error) => {
                        if error.code == "plan_stale" {
                            this.plan = None;
                        }
                        this.error = Some(error.message);
                    }
                }
            });
        })
        .detach();
    }

    fn open(&self, folder: &str, head: String, cx: &mut Context<Self>) {
        self.owner.update(cx, |m, cx| {
            m.close_overlay(cx);
            m.open_review(folder, head, cx);
        });
    }
}

impl Render for Import {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let busy = self.active.is_some();
        let mut body = v_flex()
            .flex_shrink_0()
            .p(px(16.))
            .gap(px(9.))
            .text_size(px(TEXT_S))
            .child(div().text_color(t.text2).child(wrapped(format!(
                "{}  ·  Remotes  {}",
                self.root,
                self.remotes.join(", ")
            ))))
            .child("Pull or merge request")
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(field(&self.request, window, cx).flex_1())
                    .when(self.remotes.len() > 1, |row| {
                        row.child("Remote")
                            .child(field(&self.remote, window, cx).w(px(110.)))
                    })
                    .child(
                        btn(
                            "preview-request",
                            if busy && self.plan.is_none() {
                                "Checking…"
                            } else {
                                "Preview"
                            },
                        )
                        .disabled(busy || self.request.read(cx).is_empty())
                        .on_click(cx.listener(|this, _, _, cx| this.preview(cx))),
                    ),
            );
        if let Some(plan) = &self.plan {
            let address = plan
                .project
                .as_ref()
                .map(|p| p.address())
                .unwrap_or_else(|| "local project".into());
            body = body
                .child(
                    div()
                        .border_t_1()
                        .border_color(t.border2)
                        .pt(px(10.))
                        .child(wrapped(format!(
                            "{}  ·  {}  ·  {}",
                            address, plan.remote, plan.reference
                        ))),
                )
                .child(
                    div()
                        .font_family(t.mono.clone())
                        .child(selectable("request-head", plan.head.clone()).wrap()),
                );
            for (idx, existing) in plan.existing.iter().enumerate() {
                let path = existing.to_string_lossy().into_owned();
                let head = plan.head.clone();
                body =
                    body.child(
                        h_flex()
                            .gap(px(8.))
                            .child(div().flex_1().child(wrapped(path.clone())))
                            .child(
                                btn(
                                    SharedString::from(format!("existing-review-{idx}")),
                                    "Open existing",
                                )
                                .disabled(busy)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| this.open(&path, head.clone(), cx),
                                )),
                            ),
                    );
            }
            let label = if busy {
                "Checking out…"
            } else {
                "Create and open"
            };
            let create = btn("checkout-request", label)
                .primary()
                .disabled(busy || self.name.read(cx).is_empty() || self.folder.read(cx).is_empty())
                .on_click(cx.listener(|this, _, _, cx| this.create(cx)));
            let hint = div().flex_1().text_color(t.text2).child(wrapped(
                "Create a working copy on this exact commit. Your current files stay in place.",
            ));
            body = body
                .child("Workspace name")
                .child(field(&self.name, window, cx).w_full())
                .child("New folder")
                .child(field(&self.folder, window, cx).w_full())
                .child(h_flex().gap(px(12.)).child(hint).child(create));
        } else if !busy {
            body = body.child(div().text_color(t.text2).child(wrapped(
                "Preview asks the configured Git remote for the head commit. \
                 No workspace is created yet.",
            )));
        }
        if let Some(message) = &self.error {
            body = body.child(div().text_color(t.danger).child(wrapped(message.clone())));
        }
        dialog::show(
            dialog::panel(
                dialog::heading("Workspace from a pull or merge request", cx),
                body,
                &self.scroll,
                window,
                cx,
            ),
            &self.trap,
            cx,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{git_repo, install, jj_repo, press, scratch};
    use gpui::TestAppContext;

    #[gpui::test]
    fn the_preview_does_not_write_and_creation_selects_the_head_in_a_new_tab(
        cx: &mut TestAppContext,
    ) {
        let dir = scratch("review-import");
        let path = jj_repo(&dir, "local");
        let origin = git_repo(&dir, "origin");
        for (root, args) in [
            (
                &origin,
                vec![
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=t@example.org",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "Requested fix",
                ],
            ),
            (&origin, vec!["update-ref", "refs/pull/22/head", "HEAD"]),
            (&path, vec!["remote", "add", "origin", &origin]),
        ] {
            let done = std::process::Command::new("git")
                .arg("-C")
                .arg(root)
                .args(args)
                .env("GIT_CONFIG_GLOBAL", dir.join("none"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .output()
                .unwrap();
            assert!(
                done.status.success(),
                "{}",
                String::from_utf8_lossy(&done.stderr)
            );
        }
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(path.clone(), cx));
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        cx.run_until_parked();
        press(keys, "cmd-k", cx);
        cx.simulate_input(keys, "workspace from pull");
        press(keys, "enter", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Import>())
            .unwrap()
            .unwrap();
        cx.simulate_input(keys, "#22");
        press(keys, "enter", cx);
        let dest = panel.read_with(cx, |p, _| {
            assert!(p.error.is_none(), "{:?}", p.error);
            let plan = p.plan.as_ref().unwrap();
            assert!(!plan.destination.exists());
            plan.destination.clone()
        });
        panel.update(cx, |p, cx| p.create(cx));
        cx.run_until_parked();
        model.read_with(cx, |m, _| {
            assert_eq!(m.tabs.len(), 2);
            assert_eq!(m.repo_path().unwrap(), dest.to_string_lossy());
            let snap = m.snapshot().unwrap();
            let node = snap
                .nodes
                .iter()
                .find(|n| Some(&n.id) == m.ui().selected_node.as_ref())
                .unwrap();
            assert_eq!(node.description, "Requested fix");
        });
    }
}
