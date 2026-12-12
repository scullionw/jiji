//! The conflict inbox: everything that needs attention, in plain language.
//! jj never blocks on a conflict — rewrites and syncs always complete, what
//! collided is recorded first-class, and other work continues meanwhile.

use gpui::{
    div, prelude::*, px, AnyElement, Context, Entity, FocusHandle, Focusable, FontWeight,
    MouseButton, MouseDownEvent, Role, ScrollHandle, SharedString, Window,
};
use jiji_core::snapshot::{
    ConflictItem, ConflictKind, ConflictSide, MutationOutcome, RepoSnapshot,
};

use crate::app::{app, AppModel};
use crate::logic::conflicts::{
    can_recover_workspace, can_resolve, can_take_side, group_conflicts, merge_tool_label,
};
use crate::logic::inspect::{find_node, split_path, summary_of};
use crate::theme::{theme, Theme, RADIUS_S, TEXT_M, TEXT_S, TEXT_XS};
use crate::ui::pinned;
use crate::ui::ScrollY as _;
use crate::ui::{
    all_clear, btn, group_head, h_flex, icon, page_bar_marked, scrollbar, tooltip, truncated,
    v_flex, wrapped, IconName, NodeExt as _, Tabbable as _, PAGE_PAD,
};

/// The rows' shared left inset: the glyph column plus its gap.
const INSET: f32 = 24.;

pub struct ConflictsView {
    app: Entity<AppModel>,
    focus: FocusHandle,
    busy: Option<String>,
    /// The last refusal, shown under the item it belongs to.
    error: Option<(String, String)>,
    scroll: ScrollHandle,
}

impl Focusable for ConflictsView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ConflictsView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let app = app(cx);
        cx.observe(&app, |_, _, cx| cx.notify()).detach();
        Self {
            app,
            focus: cx.focus_handle(),
            busy: None,
            error: None,
            scroll: ScrollHandle::new(),
        }
    }

    fn run(
        &mut self,
        item: String,
        cx: &mut Context<Self>,
        start: impl FnOnce(
            &mut AppModel,
            &mut Context<AppModel>,
        ) -> gpui::Task<crate::host::HostResult<MutationOutcome>>,
    ) {
        if self.busy.is_some() {
            return;
        }
        self.error = None;
        self.busy = Some(item.clone());
        let task = self.app.update(cx, start);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.busy = None;
                if let Err(error) = result {
                    this.error = Some((item, error.message));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// A conflict can belong to a change outside the current view.
    fn render_head(
        &self,
        item: &ConflictItem,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let group = SharedString::from(format!("conflict-head-{}", item.id));
        let (glyph, color) = match item.kind {
            ConflictKind::File => ("×", t.danger),
            ConflictKind::Bookmark => ("??", t.danger),
            ConflictKind::StaleWorkspace => ("!", t.warn),
        };
        let mut summary = div()
            .flex_1()
            .min_w_0()
            .text_size(px(TEXT_M))
            .font_weight(FontWeight::MEDIUM)
            .text_color(t.text1)
            .child(item.summary.clone());
        let mut head = h_flex()
            .id(SharedString::from(format!("conflict-{}", item.id)))
            .group(group.clone())
            .gap(px(8.))
            .min_w_0()
            .rounded(px(RADIUS_S))
            .child({
                let cell = div().w(px(16.)).flex_shrink_0().flex().justify_center();
                // A conflicted commit wears the graph's own conflict
                // station; the other kinds keep jj's marks.
                if item.kind == ConflictKind::File {
                    cell.child(crate::ui::node_mark(
                        crate::ui::Mark::Conflict,
                        t.danger,
                        13.,
                    ))
                } else {
                    cell.font_family(t.mono.clone())
                        .text_size(px(TEXT_M))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(color)
                        .child(glyph)
                }
            });
        if let Some(id) = &item.node_id {
            summary = summary.group_hover(group.clone(), |style| style.text_color(t.accent_strong));
            let (app, target) = (self.app.clone(), id.clone());
            head = head
                .role(Role::Button)
                .aria_label(format!("{}, {id}", item.summary))
                .aria_description("Open in the workbench")
                .tabbable(cx)
                .cursor_pointer()
                .tooltip(tooltip(format!("Open {id} in the workbench")))
                .on_click(move |_, _, cx| app.update(cx, |model, cx| model.reveal_change(target.clone(), cx)))
                .child(summary)
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap(px(2.))
                        .font_family(t.mono.clone())
                        .text_size(px(TEXT_XS))
                        .text_color(t.text3)
                        .group_hover(group, |style| style.text_color(t.accent_strong))
                        .child(id.clone())
                        .child(icon(IconName::ChevronRight, 11., t.text3)),
                );
        } else {
            head = head.child(summary);
        }
        head.into_any_element()
    }

    fn render_item(
        &self,
        item: &ConflictItem,
        snapshot: &RepoSnapshot,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let node = item
            .node_id
            .as_deref()
            .and_then(|id| find_node(snapshot, id));
        let mut row = v_flex()
            .gap(px(8.))
            .py(px(12.))
            .px(px(PAGE_PAD))
            .border_b_1()
            .border_color(t.border2)
            .child(self.render_head(item, cx));
        let resolving = self.app.read(cx).ui().resolving_conflict.clone();
        let busy = resolving.is_some() || self.busy.is_some();
        match item.kind {
            ConflictKind::File => {
                let tool = snapshot.resolve_tool.as_deref().map(merge_tool_label);
                let resolvable = can_resolve(snapshot, item.node_id.as_deref());
                // Taking a side needs no merge tool, so it can render when
                // Resolve cannot.
                let takeable = can_take_side(snapshot, item.node_id.as_deref());
                let mut paths = v_flex()
                    .gap(px(2.))
                    .pl(px(INSET))
                    .font_family(t.mono.clone())
                    .text_size(px(TEXT_S));
                for (index, path) in item.paths.iter().enumerate() {
                    let (dir, name) = split_path(path);
                    let waiting = resolving.as_ref().is_some_and(|(change, file)| {
                        Some(change) == item.node_id.as_ref() && file == path
                    });
                    let menu_node = item.node_id.clone();
                    let menu_path = path.clone();
                    let target = item.node_id.clone().map(|id| (id, path.clone()));
                    let mut line = h_flex()
                        .id(SharedString::from(format!(
                            "conflict-path-{}-{index}",
                            item.id
                        )))
                        .gap(px(8.))
                        .min_w_0()
                        .min_h(px(26.))
                        .on_mouse_down(MouseButton::Right, move |event: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            app(cx).update(cx, |model, cx| {
                                model.open_conflict_menu(
                                    menu_node.as_deref(),
                                    &menu_path,
                                    event.position,
                                    cx,
                                )
                            });
                        })
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(Theme::fade(t.danger, 0.7))
                                .child("×"),
                        )
                        .child(
                            h_flex()
                                .id(SharedString::from(format!("open-{}-{index}", item.id)))
                                .when_some(target, |label, (id, file)| {
                                    label
                                        .role(Role::Button)
                                        .tabbable(cx)
                                        .aria_label(format!("Open {file} in {id}"))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(t.bg_hover))
                                        .tooltip(tooltip("Open the conflict in the diff"))
                                        .on_click(move |_, _, cx| app(cx).update(cx, |model, cx| {
                                            model.reveal_file(id.clone(), Some(file.clone()), cx);
                                        }))
                                })
                                .min_w(px(40.))
                                .flex_shrink_1()
                                .overflow_hidden()
                                .child(
                                    div()
                                        .flex_shrink_0()
                                        .text_color(t.text3)
                                        .child(dir.to_owned()),
                                )
                                .child(
                                    div()
                                        .min_w(px(20.))
                                        .flex_shrink_1()
                                        .text_color(t.text1)
                                        .child(truncated(name.to_owned())),
                                ),
                        )
                        .child(div().flex_1());
                    if let Some(origin) = item.inherited.get(path) {
                        let (origin, file) = (origin.clone(), path.clone());
                        line = line.child(
                            div().font_family(crate::theme::FONT_UI).child(btn(
                                SharedString::from(format!("source-{}-{index}", item.id)),
                                format!("Inherited from {origin}"),
                            )
                            .small()
                            .tooltip("Open the earlier conflict. Resolving it there can fix dependent changes too.")
                            .on_click(move |_, _, cx| app(cx).update(cx, |model, cx| {
                                model.reveal_file(origin.clone(), Some(file.clone()), cx);
                            }))),
                        );
                    }
                    let Some(change) = node.map(|node| node.id.clone()) else {
                        paths = paths.child(line);
                        continue;
                    };
                    // Per-path verbs sit together on the row's right edge:
                    // the instant side-picks first, the tool hand-off last.
                    let mut verbs = h_flex()
                        .flex_shrink_0()
                        .gap(px(4.))
                        .font_family(crate::theme::FONT_UI);
                    if takeable {
                        for (side, label, tip) in [
                            (
                                ConflictSide::Ours,
                                "Take ours",
                                "Keep side #1 of the conflict — usually the rebase destination's \
                                 version (jj resolve --tool :ours)",
                            ),
                            (
                                ConflictSide::Theirs,
                                "Take theirs",
                                "Keep side #2 of the conflict — usually this change's own version \
                                 (jj resolve --tool :theirs)",
                            ),
                        ] {
                            let (item_id, change, path) =
                                (item.id.clone(), change.clone(), path.clone());
                            verbs = verbs.child(
                                btn(
                                    SharedString::from(format!("take-{}-{index}-{label}", item.id)),
                                    label,
                                )
                                .small()
                                .disabled(busy)
                                .tooltip(tip)
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        let (change, path) = (change.clone(), path.clone());
                                        this.run(item_id.clone(), cx, |model, cx| {
                                            model.mutate(cx, move |backend, repo| {
                                                backend.resolve_conflict_take(
                                                    repo, &change, &path, side,
                                                )
                                            })
                                        })
                                    },
                                )),
                            );
                        }
                    }
                    if let (true, Some(tool)) = (resolvable, tool) {
                        let (item_id, change, path) =
                            (item.id.clone(), change.clone(), path.clone());
                        verbs = verbs.child(
                            btn(
                                SharedString::from(format!("resolve-{}-{index}", item.id)),
                                if waiting {
                                    format!("Waiting for {tool}…")
                                } else {
                                    format!("Resolve in {tool}")
                                },
                            )
                            .small()
                            .armed(true)
                            .disabled(busy)
                            .tooltip(format!(
                                "Open the 3-way merge in {tool} and record the saved result"
                            ))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.run(item_id.clone(), cx, |model, cx| {
                                        model.resolve_conflict(change.clone(), path.clone(), cx)
                                    })
                                },
                            )),
                        );
                    }
                    line = line.child(verbs);
                    paths = paths.child(line);
                }
                if item.more_paths > 0 {
                    paths = paths.child(
                        div()
                            .min_h(px(26.))
                            .flex()
                            .items_center()
                            .text_color(t.text3)
                            .child(format!("+ {} more conflicted files", item.more_paths)),
                    );
                }
                row = row.child(paths);
            }
            ConflictKind::Bookmark => {
                let mut targets = v_flex().gap(px(4.)).pl(px(INSET));
                for (index, id) in item.targets.iter().enumerate() {
                    let title = find_node(snapshot, id)
                        .map(|n| summary_of(&n.description))
                        .unwrap_or_default();
                    let (app, jump) = (self.app.clone(), id.clone());
                    let chip = h_flex()
                        .id(SharedString::from(format!("target-{}-{index}", item.id)))
                        .gap(px(8.))
                        .min_w_0()
                        .flex_1()
                        .h(px(26.))
                        .rounded(px(RADIUS_S))
                        .text_size(px(TEXT_S))
                        .text_color(t.text2)
                        .role(Role::Button)
                        .aria_label(format!("Go to {id} {title}"))
                        .tabbable(cx)
                        .cursor_pointer()
                        .hover(|s| s.bg(t.bg_hover).text_color(t.accent_strong))
                        .tooltip(tooltip(format!("Go to {id}")))
                        .on_click(move |_, _, cx| app.update(cx, |m, cx| m.reveal_change(jump.clone(), cx)))
                        .child(div().flex_shrink_0().font_family(t.mono.clone()).child(id.clone()))
                        .child(div().min_w_0().child(truncated(title.to_owned())));
                    let mut line = h_flex().gap(px(8.)).child(chip);
                    if let (Some(name), Some(op)) =
                        (item.bookmark_name(), snapshot.operations.first())
                    {
                        let (name, target, op, key) =
                            (name.to_owned(), id.clone(), op.id.clone(), item.id.clone());
                        line = line.child(
                            btn(
                                SharedString::from(format!("point-{key}-{index}")),
                                "Point here",
                            )
                            .small()
                            .disabled(busy)
                            .tooltip(format!("Resolve {name} by pointing it to {target}"))
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    let (name, target, op) =
                                        (name.clone(), target.clone(), op.clone());
                                    this.run(key.clone(), cx, |model, cx| {
                                        model.mutate(cx, move |backend, repo| {
                                            backend.move_bookmark_at_operation(
                                                repo,
                                                &name,
                                                &target,
                                                Some(&op),
                                            )
                                        })
                                    })
                                },
                            )),
                        );
                    }
                    targets = targets.child(line);
                }
                row = row.child(targets);
            }
            ConflictKind::StaleWorkspace => {
                // The recovery only reaches the workspace Jiji has open;
                // sibling cards explain the CLI route.
                let note = div().text_size(px(TEXT_XS)).text_color(t.text3);
                if can_recover_workspace(snapshot, item) {
                    let item_id = item.id.clone();
                    row = row.child(
                        h_flex()
                            .gap(px(12.))
                            .pl(px(INSET))
                            .min_h(px(26.))
                            .child(note.flex_1().min_w_0().child(
                                "Local edits are saved first, then the working copy catches up \
                                 to where the repo moved.",
                            ))
                            .child(
                                btn(
                                    SharedString::from(format!("update-{}", item.id)),
                                    if self.busy.as_ref() == Some(&item.id) {
                                        "Updating…"
                                    } else {
                                        "Update workspace"
                                    },
                                )
                                .small()
                                .armed(true)
                                .disabled(busy)
                                .tooltip(
                                    "Record on-disk edits, then check out the repo's current \
                                     position (jj workspace update-stale)",
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.run(item_id.clone(), cx, |model, cx| {
                                            model.mutate(cx, |backend, repo| backend.update_stale_workspace(repo))
                                        })
                                    },
                                )),
                            ),
                    );
                } else {
                    row = row.child(note.pl(px(INSET)).child(crate::ui::rich(
                        "Jiji can only update the workspace it has open — run **jj workspace \
                         update-stale** inside this one.",
                        cx,
                    )));
                }
            }
        }
        if let Some((_, message)) = self.error.as_ref().filter(|(of, _)| *of == item.id) {
            row = row.child(
                div()
                    .id(SharedString::from(format!("conflict-error-{}", item.id)))
                    .alert(message.clone())
                    .pl(px(INSET))
                    .text_size(px(TEXT_XS))
                    .text_color(t.danger)
                    .child(message.clone()),
            );
        }
        row.into_any_element()
    }
}

impl Render for ConflictsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let Some(snapshot) = self.app.read(cx).snapshot().cloned() else {
            return div().into_any_element();
        };
        let root = div()
            .id("conflicts")
            .key_context("Conflicts")
            .track_focus(&self.focus)
            .relative()
            .size_full();
        let groups = group_conflicts(&snapshot);
        if groups.is_empty() {
            return root
                .child(all_clear(
                    "No conflicts",
                    "Everything applies cleanly. Rewrites and syncs that collide land here as \
                     items to resolve, never as a blocked command.",
                    cx,
                ))
                .into_any_element();
        }
        // Block flow: see the Operations page's column.
        let mut column = div().w_full().pb(px(32.));
        let mut total = 0;
        for group in &groups {
            total += group.items.len();
            // The group's name stays in view while its items scroll by;
            // under it, once, what this kind of conflict is and what to do.
            let heading = group_head(group.key.title(), Some(group.items.len()), None, cx);
            let mut section = div().child(
                div()
                    .flex()
                    .max_w(px(820.))
                    .py(px(10.))
                    .px(px(PAGE_PAD))
                    .text_size(px(TEXT_S))
                    .line_height(gpui::relative(1.5))
                    .text_color(t.text3)
                    .child(wrapped(group.key.blurb())),
            );
            section = section.child(div().h(px(1.)).bg(t.border2));
            for item in &group.items {
                section = section.child(self.render_item(item, &snapshot, cx));
            }
            column = column.child(pinned(heading, section));
        }
        root.child(
            v_flex()
                .size_full()
                .child(page_bar_marked(
                    Some((
                        crate::app::Section::Conflicts.glyph(),
                        crate::app::Section::Conflicts.hue(&theme(cx)),
                    )),
                    "Conflicts",
                    Some(total.to_string()),
                    cx,
                ))
                .child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .child(
                            div()
                                .id("conflicts-scroll")
                                .size_full()
                                .scroll_y()
                                .track_scroll(&self.scroll)
                                .child(column),
                        )
                        .child(scrollbar("conflicts-scrollbar", &self.scroll)),
                ),
        )
        .into_any_element()
    }
}
