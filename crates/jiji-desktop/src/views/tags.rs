//! Choose a tag by name, then confirm against the loaded operation.
//! Nothing is fetched by this panel. Targets come from the last sync.
use super::dialog;
use crate::app::app;
use crate::theme::{theme, TEXT_S};
use crate::ui::{
    btn, focus::Trap, h_flex, input::field, truncated, v_flex, wrapped, InputEvent, TextInput,
};
use gpui::{
    div, prelude::*, px, AnyView, App, ClipboardItem, Context, Entity, ScrollHandle, Window,
};
use jiji_core::tags::{Action, Index};
use std::path::PathBuf;
use std::sync::Arc;

struct Tags {
    owner: gpui::Entity<crate::app::AppModel>,
    root: String,
    revision: String,
    name: Entity<TextInput>,
    catalog: Option<Arc<Index>>,
    plan: Option<(String, Action)>,
    page: usize,
    busy: bool,
    offline: bool,
    error: Option<String>,
    scroll: ScrollHandle,
    trap: Trap,
}

pub fn build(window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<Tags>| {
        let model = app(window, cx);
        let (revision, seed) = model.update(cx, |m, _| std::mem::take(&mut m.tag_seed));
        let name = cx.new(|cx| {
            TextInput::new(window, cx)
                .placeholder("Find a tag or name a new one")
                .label("Tag name")
        });
        name.update(cx, |i, cx| {
            i.set_text(seed, cx);
            i.focus(window, cx);
        });
        cx.subscribe(&name, |this, _, event, cx| match event {
            InputEvent::Submit if this.plan.is_some() => this.apply(cx),
            InputEvent::Submit => this.choose(cx),
            InputEvent::Cancel if this.plan.is_none() => dialog::dismiss(&this.owner, cx),
            InputEvent::Cancel | InputEvent::Change => {
                this.plan = None;
                this.page = 0;
                this.error = None;
                this.scroll.set_offset(Default::default());
                cx.notify();
            }
            _ => {}
        })
        .detach();
        let m = model.read(cx);
        let mut this = Tags {
            owner: app(window, cx),
            root: m.repo_path().unwrap_or_default(),
            revision,
            name,
            catalog: None,
            plan: None,
            busy: false,
            page: 0,
            offline: m.on_remote() || m.host.forge.api.offline(),
            error: None,
            scroll: ScrollHandle::new(),
            trap: Trap::new(cx),
        };
        this.load(cx);
        this
    })
    .into()
}

const PAGE: usize = 40;

impl Tags {
    fn load(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.page = 0;
        self.scroll.set_offset(Default::default());
        self.busy = true;
        self.catalog = None;
        self.error = None;
        self.plan = None;
        let path = PathBuf::from(&self.root);
        let task = self
            .owner
            .read(cx)
            .bg(cx, move |host| host.backend_for(&path).tags(&path));
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(index) => this.catalog = Some(Arc::new(index)),
                    Err(e) => this.error = Some(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn choose(&mut self, cx: &mut Context<Self>) {
        let name = self.name.read(cx).text().trim().to_owned();
        if self.busy || name.is_empty() {
            return;
        }
        let Some(catalog) = &self.catalog else { return };
        let revision = self.revision.clone();
        let action = if let Some(tag) = catalog
            .tags
            .iter()
            .find(|t| t.name == name && !t.local.is_empty())
        {
            if !tag.conflicted && tag.local.len() == 1 && tag.local[0].starts_with(&revision) {
                self.error = Some("This tag already points at the selected commit.".into());
                cx.notify();
                return;
            }
            Action::Move { revision }
        } else {
            Action::Create { revision }
        };
        self.prepare(name, action, cx);
    }

    fn prepare(&mut self, name: String, action: Action, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.plan = Some((name, action));
        self.error = None;
        self.scroll.set_offset(Default::default());
        cx.notify();
    }

    fn apply(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let (Some(index), Some((name, action))) = (&self.catalog, &self.plan) else {
            return;
        };
        let model = self.owner.clone();
        if model.read(cx).repo_path().as_ref() != Some(&self.root) {
            self.error = Some("The active repository changed. Reopen Tags.".into());
            cx.notify();
            return;
        }
        if self.offline && matches!(action, Action::Publish(_) | Action::DeletePublished(_)) {
            return;
        }
        let (name, action, op) = (name.clone(), action.clone(), index.operation_id.clone());
        self.busy = true;
        self.error = None;
        self.name.update(cx, |i, cx| i.set_disabled(true, cx));
        let task = model.update(cx, |m, cx| {
            m.mutate(cx, move |backend, path| {
                backend.update_tag(path, &name, &action, &op)
            })
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = false;
                this.name.update(cx, |i, cx| i.set_disabled(false, cx));
                match result {
                    Ok(_) => dialog::dismiss(&this.owner, cx),
                    Err(e) => {
                        // A multi-remote action can partially succeed.
                        // Reload the ledger before allowing another attempt.
                        this.load(cx);
                        this.error = Some(e.message);
                        cx.notify();
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn preview(&self, name: &str, action: &Action, cx: &mut Context<Self>) -> gpui::Div {
        let t = theme(cx);
        let existing = self
            .catalog
            .as_ref()
            .and_then(|i| i.tags.iter().find(|tag| tag.name == name))
            .map(|tag| tag.local.join(", "))
            .unwrap_or_default();
        let (verb, note, danger) = match action {
            Action::Create { revision } => (
                "Create tag",
                format!(
                    "Point a lightweight tag at {revision}. By default jj protects that \
                     commit and its ancestors from edits."
                ),
                false,
            ),
            Action::Move { revision } => (
                "Move tag",
                format!(
                    "Replace {existing} with {revision} locally. Other clones and published \
                     tags stay unchanged."
                ),
                true,
            ),
            Action::DeleteLocal => (
                "Delete local tag",
                format!(
                    "Remove the local tag at {existing}. Published copies stay in place. \
                     Undo may not restore a Git annotation or signature."
                ),
                true,
            ),
            Action::Publish(dest) => (
                "Publish tag",
                format!(
                    "Send {existing} and its history to {} ({}). Existing release tags \
                     are protected. Local undo cannot recall a push.",
                    dest.name, dest.address
                ),
                false,
            ),
            Action::DeletePublished(destinations) => {
                let where_to = destinations
                    .iter()
                    .map(|d| format!("{} ({})", d.name, d.address))
                    .collect::<Vec<_>>()
                    .join(", ");
                (
                    "Delete everywhere",
                    format!(
                        "Delete {existing} on these tracked remotes, then locally. {where_to}. \
                         This cannot be undone remotely. A failure leaves the local tag in place."
                    ),
                    true,
                )
            }
        };
        let confirm = btn("confirm-tag", verb)
            .disabled(self.busy)
            .on_click(cx.listener(|this, _, _, cx| this.apply(cx)));
        v_flex()
            .gap(px(12.))
            .child(wrapped(format!("{verb}  ·  {name}")))
            .child(div().text_color(t.text2).child(wrapped(note)))
            .child(
                h_flex()
                    .gap(px(8.))
                    .child(div().flex_1())
                    .child(
                        btn("tag-cancel", "Back")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.plan = None;
                                cx.notify();
                            })),
                    )
                    .child(if danger {
                        confirm.danger_solid()
                    } else {
                        confirm.primary()
                    }),
            )
    }
}

impl Render for Tags {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let bar = dialog::heading("Tags", cx).child(
            btn("tag-refresh", "Refresh")
                .disabled(self.busy)
                .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
        );
        let mut body = v_flex()
            .flex_shrink_0()
            .p(px(14.))
            .gap(px(10.))
            .text_size(px(TEXT_S))
            .child(div().text_color(t.text2).child(truncated(format!(
                "Selected commit  {}  ·  {}",
                self.revision, self.root
            ))));
        let name = self.name.read(cx).text().trim().to_owned();
        let selected = self
            .catalog
            .as_ref()
            .and_then(|i| i.tags.iter().find(|tag| tag.name == name));
        let local = selected.is_some_and(|tag| !tag.local.is_empty());
        let here = selected.is_some_and(|tag| {
            !tag.conflicted && tag.local.len() == 1 && tag.local[0].starts_with(&self.revision)
        });
        body = body.child(
            h_flex()
                .gap(px(8.))
                .child(field(&self.name, window, cx).flex_1())
                .when(self.plan.is_none(), |row| {
                    row.child(
                        btn(
                            "choose-tag",
                            if here {
                                "At selection"
                            } else if local {
                                "Move here…"
                            } else {
                                "Create…"
                            },
                        )
                        .disabled(self.busy || self.catalog.is_none() || name.is_empty() || here)
                        .on_click(cx.listener(|this, _, _, cx| this.choose(cx))),
                    )
                }),
        );
        if let Some(message) = &self.error {
            body = body.child(div().text_color(t.danger).child(wrapped(message.clone())));
        }
        if self.busy {
            body = body.child(if self.plan.is_some() {
                "Updating tag…"
            } else {
                "Reading tags…"
            });
        }
        if let Some((name, action)) = &self.plan {
            body = body.child(self.preview(name, action, cx));
        } else if let Some(index) = self.catalog.clone() {
            if let Some(tag) = selected {
                let copy = name.clone();
                let mut actions = h_flex().flex_wrap().gap(px(5.)).child(
                    btn("copy-tag", "Copy name")
                        .small()
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                        }),
                );
                if local {
                    let which = name.clone();
                    actions = actions.child(
                        btn("remove-tag", "Delete locally…")
                            .small()
                            .danger()
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.prepare(which.clone(), Action::DeleteLocal, cx)
                            })),
                    );
                    if !self.offline {
                        if let Ok(destinations) = index.tracked(tag) {
                            let which = name.clone();
                            actions = actions.child(
                                btn("remove-remote-tag", "Delete everywhere…")
                                    .small()
                                    .danger()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.prepare(
                                            which.clone(),
                                            Action::DeletePublished(destinations.clone()),
                                            cx,
                                        )
                                    })),
                            );
                        }
                        if !tag.conflicted {
                            for (i, dest) in index.destinations.iter().enumerate() {
                                if tag.remotes.iter().any(|remote| remote.name == dest.name) {
                                    continue;
                                }
                                let (which, dest) = (name.clone(), dest.clone());
                                actions = actions.child(
                                    btn(("publish-tag", i), format!("Publish to {}…", dest.name))
                                        .small()
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.prepare(
                                                which.clone(),
                                                Action::Publish(dest.clone()),
                                                cx,
                                            )
                                        })),
                                );
                            }
                        }
                    }
                }
                body = body.child(actions);
            }
            let query = name.to_lowercase();
            let matches = index
                .tags
                .iter()
                .filter(|tag| query.is_empty() || tag.name.to_lowercase().contains(&query))
                .collect::<Vec<_>>();
            let count = matches.len();
            let pages = count.div_ceil(PAGE);
            self.page = self.page.min(pages.saturating_sub(1));
            let summary = if self.offline {
                "Offline"
            } else {
                "As of last sync"
            };
            let mut title = h_flex()
                .gap(px(6.))
                .text_color(t.text2)
                .child(div().flex_1().child(format!(
                    "{count} {}  ·  {summary}",
                    if count == 1 { "match" } else { "matches" }
                )));
            if pages > 1 {
                title = title
                    .child(
                        btn("tag-prev", "Previous")
                            .small()
                            .disabled(self.page == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page = this.page.saturating_sub(1);
                                cx.notify();
                            })),
                    )
                    .child(format!("{} / {pages}", self.page + 1))
                    .child(
                        btn("tag-next", "Next")
                            .small()
                            .disabled(self.page + 1 >= pages)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.page += 1;
                                cx.notify();
                            })),
                    );
            }
            body = body.child(title);
            if count == 0 {
                body = body.child(div().text_color(t.text2).child(wrapped(
                    "Choose a new name to tag the selected commit. \
                     You can review the target before creating it.",
                )));
            }
            for (i, tag) in matches
                .into_iter()
                .skip(self.page * PAGE)
                .take(PAGE)
                .enumerate()
            {
                let which = tag.name.clone();
                let mut row = h_flex()
                    .gap(px(6.))
                    .child(div().flex_1().min_w_0().child(truncated(which.clone())))
                    .child(
                        btn(("tag-pick", i), "Manage")
                            .small()
                            .disabled(which == name)
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.name.update(cx, |input, cx| {
                                    input.set_text(which.clone(), cx);
                                    input.focus(w, cx);
                                });
                                this.page = 0;
                                this.error = None;
                                this.scroll.set_offset(Default::default());
                                cx.notify();
                            })),
                    );
                let mut targets = vec![];
                if !tag.local.is_empty() {
                    targets.push(format!(
                        "{} {}",
                        if tag.conflicted { "Conflict" } else { "Local" },
                        short(&tag.local)
                    ));
                }
                for remote in &tag.remotes {
                    targets.push(format!(
                        "{}{} {}",
                        remote.name,
                        if remote.tracked { "" } else { " (untracked)" },
                        short(&remote.targets)
                    ));
                }
                if let [commit] = tag.local.as_slice() {
                    let (root, commit) = (self.root.clone(), commit.clone());
                    row = row.child(btn(("tag-show", i), "Show commit").small().on_click(
                        move |_, window, cx| {
                            app(window, cx).update(cx, |m, cx| {
                                m.close_overlay(cx);
                                m.open_target(&root, commit.clone(), None, cx);
                            });
                        },
                    ));
                }
                let desc = targets.join("  ·  ");
                body = body.child(
                    v_flex()
                        .border_t_1()
                        .border_color(t.border2)
                        .pt(px(6.))
                        .gap(px(3.))
                        .child(row)
                        .child(div().text_color(t.text2).child(if tag.name == name {
                            wrapped(desc)
                        } else {
                            truncated(desc)
                        })),
                );
            }
        }
        dialog::show(
            dialog::panel(bar, body, &self.scroll, window, cx),
            &self.trap,
            cx,
        )
    }
}

fn short(targets: &[String]) -> String {
    targets
        .iter()
        .map(|s| s.chars().take(12).collect::<String>())
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::Shell;
    use crate::testing::{install, jj_repo, press, scratch};
    use gpui::TestAppContext;

    #[gpui::test]
    fn tags_preview_before_create_and_open_by_name(cx: &mut TestAppContext) {
        let dir = scratch("tags");
        let path = jj_repo(&dir, "local");
        let model = install(&dir, cx);
        model.update(cx, |m, cx| m.open_repo_at(path.clone(), cx));
        let window = cx.add_window(Shell::new);
        let keys = window.into();
        cx.run_until_parked();
        press(keys, "cmd-k", cx);
        cx.simulate_input(keys, "manage tags");
        press(keys, "enter", cx);
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Tags>())
            .unwrap()
            .unwrap();
        cx.simulate_input(keys, "v1.0");
        press(keys, "enter", cx);
        panel.read_with(cx, |p, _| {
            assert!(matches!(p.plan, Some((_, Action::Create { .. }))));
            assert!(p.catalog.as_ref().unwrap().tags.is_empty());
        });
        press(keys, "enter", cx);
        cx.run_until_parked();
        panel.read_with(cx, |p, _| assert!(p.error.is_none(), "{:?}", p.error));
        model.read_with(cx, |m, _| {
            assert!(m.overlay.is_none());
            assert!(m
                .snapshot()
                .unwrap()
                .nodes
                .iter()
                .any(|n| n.tags.iter().any(|t| t == "v1.0")));
        });
        model.update(cx, |m, cx| m.show_tags(None, "v1.0".into(), cx));
        cx.run_until_parked();
        let panel = window
            .update(cx, |shell, _, _| shell.overlay::<Tags>())
            .unwrap()
            .unwrap();
        panel.read_with(cx, |p, cx| {
            assert_eq!(p.name.read(cx).text(), "v1.0");
            assert_eq!(p.catalog.as_ref().unwrap().tags.len(), 1);
        });
    }
}
