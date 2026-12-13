//! Combine all visible versions into a single successor. Keep the diff
//! below the tray available while picking fields and previewing conflicts.

use super::*;
use gpui::{KeyDownEvent, Subscription};
use jiji_core::convergence::{Choices, Preview, Version};
use crate::ui::{btn, h_flex, input::field};
use crate::logic::text::{counted, short_id};

pub(super) struct Panel {
    plan: Option<Arc<Preview>>,
    choices: Choices,
    custom: bool,
    field: usize,
    editor: Entity<TextInput>,
    _subscription: Subscription,
    check: Option<Task<()>>,
}

const FIELDS: [&str; 4] = ["Description", "Contents", "Author", "Parents"];

fn letter(index: usize) -> String {
    if index < 26 {
        ((b'A' + index as u8) as char).to_string()
    } else {
        (index + 1).to_string()
    }
}

fn choice(v: &Version, field: usize) -> &str {
    if field == 0 {
        &v.description
    } else {
        &v.commit_id
    }
}
fn detail(v: &Version, field: usize) -> String {
    match field {
        0 => {
            if v.description.is_empty() {
                "No description".into()
            } else {
                v.description.clone()
            }
        }
        1 => format!("Contents of {}", short_id(&v.commit_id, 8)),
        2 => v.author.clone(),
        _ => v.parents.join(", "),
    }
}

impl WorkbenchView {
    pub(super) fn open_convergence(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.header.diverge_confirm = None;
        let editor = cx.new(|cx| {
            TextInput::new(window, cx)
                .label("Combined description")
                .multiline(2, 6)
        });
        let sub = cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
            InputEvent::Cancel => window.focus(&this.header.tray_focus, cx),
            InputEvent::Submit => this.submit_convergence(true, window, cx),
            _ => {}
        });
        self.header.convergence = Some(Panel {
            plan: None,
            choices: Choices::default(),
            custom: false,
            field: 0,
            editor,
            _subscription: sub,
            check: None,
        });
        window.focus(&self.header.tray_focus, cx);
        self.check_convergence(cx);
    }

    fn check_convergence(&mut self, cx: &mut Context<Self>) {
        let Some(node) = self.header_node() else {
            return;
        };
        let id = node.commit_id.clone();
        let Some(panel) = self.header.convergence.as_mut() else {
            return;
        };
        self.header.error = None;
        let choices = panel.choices.clone();
        let path = self.snapshot.repo_path.clone();
        let host = self.app.read(cx).host.clone();
        panel.check = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    host.backend_for(&path).preview_convergence(
                        std::path::Path::new(&path),
                        &id,
                        &choices,
                    )
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(panel) = this.header.convergence.as_mut() else {
                    return;
                };
                panel.check = None;
                match result {
                    Ok(plan) => panel.plan = Some(Arc::new(plan)),
                    Err(e) => this.header.error = Some(e.to_string()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn choose_version(&mut self, field: usize, index: Option<usize>, cx: &mut Context<Self>) {
        if self.header.acting {
            return;
        }
        let Some(panel) = self.header.convergence.as_mut() else {
            return;
        };
        let Some(plan) = panel.plan.as_ref() else {
            return;
        };
        let version = index.and_then(|i| plan.versions.get(i));
        if field >= 3 && version.is_some_and(|v| !v.parents_available) {
            return;
        }
        let value = version.map(|v| choice(v, field).to_owned());
        panel.field = field.min(3);
        match field {
            0 => {
                panel.custom = false;
                panel.choices.description = value;
            }
            1 => panel.choices.contents = value,
            2 => panel.choices.author = value,
            3 => panel.choices.parents = value,
            _ => {
                panel.custom = false;
                panel.choices = version.map(Version::keep).unwrap_or_default();
            }
        }
        self.check_convergence(cx);
    }

    fn edit_combined(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(panel) = self.header.convergence.as_mut() else {
            return;
        };
        let Some(plan) = &panel.plan else { return };
        if !panel.custom {
            let start = plan
                .description
                .clone()
                .unwrap_or_else(|| plan.versions[0].description.clone());
            panel.editor.update(cx, |i, cx| i.set_text(start, cx));
            panel.custom = true;
            panel.field = 0;
        }
        panel.editor.update(cx, |i, cx| i.focus(window, cx));
        cx.notify();
    }

    fn convergence_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(panel) = self.header.convergence.as_mut() else {
            return;
        };
        let key = &event.keystroke;
        let mods = key.modifiers;
        if !mods.alt
            || mods.shift
            || mods.platform
            || mods.control
            || panel.editor.read(cx).is_focused(window)
        {
            return;
        }
        let field = panel.field;
        match key.key.as_str() {
            "up" => panel.field = field.saturating_sub(1),
            "down" => panel.field = (field + 1).min(3),
            "left" => self.choose_version(field, Some(0), cx),
            "right" => self.choose_version(field, Some(1), cx),
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn convergence_ready(&self, cx: &App) -> bool {
        let Some(panel) = &self.header.convergence else {
            return false;
        };
        let Some(plan) = &panel.plan else {
            return false;
        };
        panel.check.is_none()
            && !self.header.acting
            && self.header.error.is_none()
            && plan.operation_id == self.op_id()
            && plan.choices == panel.choices
            && (plan.ready()
                || panel.custom
                    && plan.author.is_some()
                    && plan.parents.is_some()
                    && !panel.editor.read(cx).text().contains('\0'))
    }

    pub(super) fn submit_convergence(
        &mut self,
        resolve: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.convergence_ready(cx) {
            return;
        }
        let panel = self.header.convergence.as_ref().unwrap();
        let plan = panel.plan.as_ref().unwrap();
        let id = plan.versions[0].commit_id.clone();
        let op = plan.operation_id.clone();
        let mut choices = plan.choices.clone();
        if panel.custom {
            choices.description = Some(panel.editor.read(cx).text().to_owned());
        }
        let first = plan.conflicts.first().filter(|_| resolve).cloned();
        let repo = self.snapshot.repo_path.clone();
        let task = self.app.update(cx, |m, cx| {
            m.mutate(cx, move |backend, path| {
                backend.converge(path, &id, &choices, &op)
            })
        });
        let app = self.app.clone();
        let task = cx.spawn(async move |_, cx| {
            let outcome = task.await?;
            if let (Some(id), Some(file)) = (&outcome.target_change, first) {
                app.update(cx, |m, cx| {
                    if m.repo_path().as_ref() == Some(&repo) {
                        m.reveal_file(id.clone(), Some(file), cx);
                    }
                });
            }
            Ok(outcome)
        });
        self.run_panel(task, window, cx);
    }

    pub(super) fn render_convergence(
        &mut self,
        node: &GraphNode,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let acting = self.header.acting;
        let stale = self
            .header
            .convergence
            .as_ref()
            .and_then(|p| p.plan.as_ref())
            .is_some_and(|p| p.operation_id != self.op_id());
        let ready = self.convergence_ready(cx);
        let mut tray = self
            .tray(false, "Combine divergent versions", cx)
            .on_key_down(cx.listener(Self::convergence_key));
        let mut buttons = vec![self.cancel_button("Cancel", cx)];
        if stale || self.header.error.is_some() {
            buttons.push(
                btn("combine-refresh", "Refresh plan")
                    .disabled(acting)
                    .on_click(cx.listener(|this, _, _, cx| this.check_convergence(cx)))
                    .into_any_element(),
            );
        }
        let panel = self.header.convergence.as_ref().unwrap();
        let busy = panel.check.is_some();
        let Some(plan) = panel.plan.clone() else {
            tray = tray.child(self.tray_title("Combine versions", node.change_id.clone(), cx));
            return tray
                .child(self.confirm_row(
                    if busy {
                        "Checking versions…".into()
                    } else {
                        String::new()
                    },
                    buttons,
                    cx,
                ))
                .into_any_element();
        };
        let mut summary = h_flex()
            .gap(px(6.))
            .flex_wrap()
            .child(self.tray_title(
                &format!("Combine **{}**", node.change_id),
                counted(plan.versions.len(), "version"),
                cx,
            ))
            .child(div().flex_1())
            .child(
                btn("combine-reset", "Use jj defaults")
                    .small()
                    .disabled(acting)
                    .on_click(cx.listener(|this, _, _, cx| this.choose_version(4, None, cx))),
            );
        let mut body = v_flex()
            .id("combine-fields")
            .max_h(px(
                (f32::from(window.viewport_size().height) * 0.46 - 65.).clamp(135., 450.)
            ))
            .mt(px(6.))
            .gap(px(4.))
            .text_size(px(TEXT_S))
            .text_color(t.text2)
            .scroll_y();
        for (i, v) in plan.versions.iter().enumerate() {
            let name = letter(i);
            summary = summary.child(
                btn(("combine-keep", i), format!("Keep {name}"))
                    .small()
                    .tooltip(format!("Use all fields from {}", short_id(&v.commit_id, 8)))
                    .disabled(!v.parents_available || acting)
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.choose_version(4, Some(i), cx)),
                    ),
            );
            let mut row = h_flex()
                .gap(px(6.))
                .child(
                    div()
                        .font_family(t.mono.clone())
                        .child(format!("{name}  {}", short_id(&v.commit_id, 8))),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .child(title_or_none(&v.description).to_owned()),
                );
            if i > 0 {
                let id = self
                    .snapshot
                    .nodes
                    .iter()
                    .find(|n| v.commit_id.starts_with(&n.commit_id))
                    .map(|n| n.id.clone());
                if let Some(id) = id {
                    let on = self.compare == CompareMode::Change(id.clone());
                    row = row.child(
                        btn(("combine-diff", i), format!("Compare A / {name}"))
                            .small()
                            .selected(on)
                            .tooltip("Compare the two versions in the diff below")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.set_compare(
                                    if on {
                                        CompareMode::Parent
                                    } else {
                                        CompareMode::Change(id.clone())
                                    },
                                    cx,
                                )
                            })),
                    );
                }
            }
            body = body.child(row);
            if !v.paths.is_empty() {
                let mut names = v.paths.join(", ");
                if v.more_paths > 0 {
                    names.push_str(&format!(" and {} more", v.more_paths));
                }
                body = body.child(
                    div()
                        .pl(px(16.))
                        .child(format!("Differs from A in {names}")),
                );
            }
        }
        tray = tray.child(summary);
        let selections = [
            &panel.choices.description,
            &panel.choices.contents,
            &panel.choices.author,
            &panel.choices.parents,
        ];
        let values = [
            plan.description.clone().map(|s| {
                if s.is_empty() {
                    "No description".into()
                } else {
                    s
                }
            }),
            if let Some(id) = &plan.choices.contents {
                Some(format!("Edits from {}", short_id(id, 8)))
            } else if plan.parents.is_none() {
                Some("Choose parents to merge".into())
            } else if plan.conflicts.is_empty() {
                Some("Merged cleanly".into())
            } else {
                Some(format!("Conflicts in {}", plan.conflicts.join(", ")))
            },
            plan.author.clone(),
            plan.parents.as_ref().map(|p| p.join(", ")),
        ];
        for (index, label) in FIELDS.into_iter().enumerate() {
            let editing = index == 0 && panel.custom;
            let hot = index == panel.field;
            let mut bar = h_flex().gap(px(4.)).flex_wrap().child(
                div()
                    .w(px(85.))
                    .text_color(if hot { t.accent_strong } else { t.text1 })
                    .child(label),
            );
            let picked = selections[index].as_deref();
            bar = bar.child(
                btn(("combine-auto", index), "Auto")
                    .small()
                    .selected(!editing && picked.is_none())
                    .disabled(acting)
                    .tooltip(format!("Let jj choose the {}", label.to_lowercase()))
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.choose_version(index, None, cx)),
                    ),
            );
            for (i, v) in plan.versions.iter().enumerate() {
                let n = index * plan.versions.len() + i;
                let enabled = index != 3 || v.parents_available;
                bar = bar.child(
                    btn(("combine-side", n), letter(i))
                        .small()
                        .selected(!editing && picked == Some(choice(v, index)))
                        .disabled(!enabled || acting)
                        .tooltip(if enabled {
                            detail(v, index)
                        } else {
                            "These parents would create a cycle".into()
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.choose_version(index, Some(i), cx)
                        })),
                );
            }
            if index == 0 {
                bar = bar.child(
                    btn("combine-edit", "Edit…")
                        .small()
                        .selected(editing)
                        .disabled(acting)
                        .on_click(
                            cx.listener(|this, _, window, cx| this.edit_combined(window, cx)),
                        ),
                );
            }
            if !editing {
                bar = bar.child(
                    div()
                        .min_w(px(102.))
                        .flex_1()
                        .pl(px(4.))
                        .text_color(if values[index].is_none() {
                            t.danger
                        } else {
                            t.text2
                        })
                        .child(
                            values[index]
                                .clone()
                                .unwrap_or_else(|| "Choose a version".into()),
                        ),
                );
            }
            body = body.child(
                div()
                    .border_t_1()
                    .border_color(t.border2)
                    .pt(px(4.))
                    .child(bar),
            );
            if editing {
                body = body.child(field(&panel.editor, window, cx));
            }
        }
        let mut lines = Vec::new();
        for (label, refs) in [
            ("Descendants", &plan.descendants),
            ("Bookmarks", &plan.bookmarks),
            ("Workspaces", &plan.workspaces),
        ] {
            if !refs.is_empty() {
                lines.push(format!("{label} · {}", refs.join(", ")));
            }
        }
        if !lines.is_empty() {
            body = body.child(div().mt(px(4.)).child(lines.join("    ")));
        }
        if !plan.conflicts.is_empty() {
            body = body.child(div().text_color(t.danger).child(format!(
                "The combined change will have {}.",
                counted(plan.conflicts.len(), "conflicted file")
            )));
            buttons.push(
                btn("combine-only", "Combine")
                    .disabled(!ready)
                    .on_click(
                        cx.listener(|this, _, window, cx| {
                            this.submit_convergence(false, window, cx)
                        }),
                    )
                    .into_any_element(),
            );
        }
        buttons.push(
            btn(
                "confirm-go",
                if acting {
                    "Combining…"
                } else if plan.conflicts.is_empty() {
                    "Combine"
                } else {
                    "Combine & resolve"
                },
            )
            .primary()
            .disabled(!ready)
            .on_click(cx.listener(|this, _, window, cx| this.submit_convergence(true, window, cx)))
            .into_any_element(),
        );
        let hint = if busy {
            "Checking…"
        } else if stale {
            "Repository changed. Refresh the plan."
        } else if !ready {
            "Choose the missing fields"
        } else {
            "⌥↑↓ field · ⌥←→ version · ⌘↵ confirm"
        };
        tray.child(body)
            .child(self.confirm_row(hint.into(), buttons, cx))
            .into_any_element()
    }
}
