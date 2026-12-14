//! The trays that open under the header: the describe editor, the
//! divergence notice, compare, squash and abandon confirmations, rebase,
//! and bookmark create and manage.

use gpui::{div, prelude::*, px, AnyElement, Context, FontWeight, Hsla, Role, Window};
use jiji_core::snapshot::{
    AbsorbPreview, BookmarkState, GraphNode, NodeKind, RebaseMode, RebasePreview, RebaseRequest,
    RepoSnapshot,
};

use super::panel::LIST_MAX_H;
use super::{kind_glyph, title_or_none, Confirm, CopyAction};
use crate::logic::inspect::{
    bookmarks_at, descendants_of, divergent_siblings, find_node,
    move_direction, resolve_compare_from, sync_label, CompareMode,
    MoveDirection,
};
use crate::logic::text::{counted, short_id};
use crate::theme::{theme, Theme, RADIUS_M, RADIUS_S, TEXT_M, TEXT_S, TEXT_XS};
use crate::ui::ScrollY as _;
use crate::ui::{
    btn, h_flex, icon,
    input::{field, grip},
    rich, segmented, selectable, tooltip, truncated, trunk_label, v_flex, IconName, NodeExt as _,
    Segment, Tabbable as _,
};
use crate::views::workbench::WorkbenchView;

pub(super) struct PlanCheck<Q, A> {
    key: (String, Q),
    answer: Option<Result<A, String>>,
    _task: gpui::Task<()>,
}

pub(super) type AbsorbCheck = PlanCheck<String, AbsorbPreview>;
pub(super) type RebaseCheck = PlanCheck<RebaseRequest, Option<RebasePreview>>;

impl WorkbenchView {
    pub(super) fn render_editor(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let saving = self.header.acting;
        let mut hint = h_flex()
            .flex_1()
            .min_w_0()
            .gap(px(4.))
            .text_size(px(TEXT_XS))
            .text_color(t.text3);
        if self.header.draft_restored {
            hint = hint.child("Unsaved draft restored ·").child(
                div()
                    .id("discard-draft")
                    .role(Role::Button)
                    .aria_label("Discard draft")
                    .tabbable(cx)
                    .text_color(t.accent_strong)
                    .cursor_pointer()
                    .hover(|style| style.text_color(t.text1))
                    .on_click(
                        cx.listener(|this, _, window, cx| this.discard_editor_draft(window, cx)),
                    )
                    .child("Discard"),
            );
        } else {
            hint = hint.child(crate::shortcuts::native_label(
                "First line becomes the summary · ⌘↵ to save",
            ));
        }
        let mut row = h_flex().mt(px(8.)).gap(px(8.)).child(hint);
        if let Some(error) = &self.header.error {
            row = row.child(
                div()
                    .id("editor-error")
                    .alert(error.clone())
                    .min_w_0()
                    .max_w(px(360.))
                    .text_size(px(TEXT_XS))
                    .text_color(t.danger)
                    .child(truncated(error.clone())),
            );
        }
        if self.snapshot.backend == "jj-lib"
            && self.header_node().is_some_and(|node| !node.is_empty)
        {
            row = row.child(
                btn("editor-generate", "Suggest…")
                    .disabled(saving)
                    .tooltip("Preview a generated description")
                    .on_click(|_, window, cx| {
                        crate::app::app(window, cx).update(cx, |m, cx| {
                            m.send_intent(
                                crate::app::UiIntent::Show(crate::app::Overlay::Description),
                                cx,
                            )
                        })
                    }),
            );
        }
        row = row
            .child(
                btn("editor-cancel", "Cancel")
                    .disabled(saving)
                    .tooltip("Close, keeping the draft for later (esc)")
                    .on_click(cx.listener(|this, _, window, cx| this.close_tray(window, cx))),
            )
            .child(
                btn("editor-save", if saving { "Saving…" } else { "Save" })
                    .primary()
                    .disabled(saving)
                    .on_click(cx.listener(|this, _, window, cx| this.save_description(window, cx))),
            );
        let focused = self.header.editor.read(cx).is_focused(window);
        self.tray(false, "Describe this change", cx)
            .child(
                div()
                    .relative()
                    .flex()
                    .min_h(px(84.))
                    .px(px(12.))
                    .py(px(8.))
                    .rounded(px(RADIUS_M))
                    .border_1()
                    .border_color(if focused { t.accent } else { t.border1 })
                    .bg(t.bg1)
                    .text_size(px(TEXT_M))
                    .line_height(px(20.))
                    .when(saving, |el| el.opacity(0.6))
                    .debug_selector(|| "describe-field".into())
                    .child(self.header.editor.clone())
                    .child(grip(&self.header.editor, "Resize description", window, cx)),
            )
            .child(row)
            .into_any_element()
    }

    pub(super) fn render_divergence(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let t = theme(cx);
        let siblings = divergent_siblings(snapshot, node);
        let acting = self.header.acting;
        let mut note = h_flex()
            .flex_wrap()
            .gap_x(px(8.))
            .gap_y(px(4.))
            .px(px(16.))
            .py(px(6.))
            .border_t_1()
            .border_color(t.border2)
            .bg(Theme::fade(t.danger, 0.06))
            .text_size(px(TEXT_S))
            .text_color(t.text2)
            .child(div().child(rich(
                &format!(
                    "Divergent change. Several commits share **{}**.",
                    node.change_id
                ),
                cx,
            )));
        let small = |id: gpui::ElementId, label: &'static str, name: String, color: Hsla| {
            div()
                .id(id)
                .role(Role::Button)
                .aria_label(name)
                .tabbable_in(t.accent)
                .h(px(18.))
                .px(px(5.))
                .rounded(px(RADIUS_S))
                .text_size(px(TEXT_XS))
                .text_color(color)
                .cursor_pointer()
                .hover(|style| style.bg(t.bg_hover))
                .child(label)
        };
        let confirming = self
            .header
            .diverge_confirm
            .as_ref()
            .map(|(choice, _)| choice);
        if node.kind != NodeKind::Immutable && node.diverged_here() && !acting {
            note = note.child(
                small(
                    "copy-combine".into(),
                    "Combine…",
                    "Combine divergent versions".into(),
                    t.accent_strong,
                )
                .debug_selector(|| "converge-open".into())
                .tooltip(tooltip(
                    "Review the result of combining all versions of this change",
                ))
                .on_click(cx.listener(|this, _, window, cx| {
                    this.toggle_tray(super::Tray::Converge, window, cx)
                })),
            );
            let label = if siblings.len() == 1 && !snapshot.may_hide_descendants() {
                "Keep both"
            } else {
                "Separate this copy"
            };
            note = note.child(
                small(
                    "copy-separate".into(),
                    label,
                    "Give this copy its own change ID".into(),
                    t.accent_strong,
                )
                .aria_expanded(confirming == Some(&CopyAction::Separate))
                .tooltip(tooltip(
                    "Keep every copy and give this one its own change ID",
                ))
                .on_click(
                    cx.listener(|this, _, _, cx| this.toggle_copy_action(CopyAction::Separate, cx)),
                ),
            );
        }
        for (ix, sibling) in siblings.iter().enumerate() {
            let commit = short_id(&sibling.commit_id, 8).to_owned();
            let (jump_id, compare_id) = (sibling.id.clone(), sibling.id.clone());
            let comparing = self.compare == CompareMode::Change(sibling.id.clone());
            let mut group = h_flex().gap(px(2.)).child(
                div()
                    .id(("copy", ix))
                    .role(Role::Button)
                    .aria_label(format!("Go to copy {commit}"))
                    .tabbable(cx)
                    .h(px(18.))
                    .px(px(5.))
                    .rounded(px(RADIUS_S))
                    .border_1()
                    .border_color(t.border1)
                    .font_family(t.mono.clone())
                    .text_size(px(TEXT_XS))
                    .cursor_pointer()
                    .hover(|style| style.bg(t.bg_hover))
                    .on_click(cx.listener(move |this, _, _, cx| this.jump_to(jump_id.clone(), cx)))
                    .child(commit.clone()),
            );
            group = group.child(
                small(
                    ("copy-compare", ix).into(),
                    "Compare",
                    format!("Compare with copy {commit}"),
                    if comparing { t.accent_strong } else { t.text2 },
                )
                .tooltip(tooltip(format!(
                    "Everything that differs between copy {commit} and this one"
                )))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_compare(CompareMode::Change(compare_id.clone()), cx)
                })),
            );
            if sibling.kind != NodeKind::Immutable && !acting {
                let choice = CopyAction::Abandon(sibling.id.clone());
                group = group.child(
                    small(
                        ("copy-abandon", ix).into(),
                        "Abandon",
                        format!("Abandon copy {commit}"),
                        t.danger,
                    )
                    .aria_expanded(confirming == Some(&choice))
                    .tooltip(tooltip(format!("Abandon copy {commit} and keep this one")))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.toggle_copy_action(choice.clone(), cx);
                    })),
                );
            }
            note = note.child(group);
        }
        if let Some(error) = &self.header.diverge_error {
            note = note.child(
                div()
                    .id("diverge-error")
                    .alert(error.clone())
                    .min_w_0()
                    .text_color(t.danger)
                    .child(truncated(error.clone())),
            );
        }
        let mut out = vec![note.into_any_element()];
        if let Some(choice) = confirming {
            let (text, confirm) = match choice {
                CopyAction::Separate => (
                    format!("Give this copy **{}** a new change ID. Its bookmarks and descendants follow it. The other copies keep **{}**.", short_id(&node.commit_id, 8), node.change_id),
                    btn("copy-confirm", if acting { "Separating…" } else { "Give new ID" }).primary(),
                ),
                CopyAction::Abandon(id) => {
                    let Some(sibling) = siblings.iter().find(|s| &s.id == id) else { return out };
                    (
                        format!("Abandon **{}** “{}” and keep this copy. Its bookmarks are deleted and its descendants move to its parents.",
                            short_id(&sibling.commit_id, 8), title_or_none(&sibling.description)),
                        btn("copy-confirm", if acting { "Abandoning…" } else { "Abandon copy" }).danger_solid(),
                    )
                }
            };
            out.push(
                h_flex()
                    .gap(px(8.))
                    .px(px(16.))
                    .py(px(10.))
                    .border_t_1()
                    .border_color(t.border2)
                    .bg(t.bg_well)
                    .text_size(px(TEXT_S))
                    .text_color(t.text2)
                    .child(div().flex_1().min_w_0().child(rich(&text, cx)))
                    .child(
                        btn("copy-cancel", "Cancel")
                            .disabled(acting)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.header.diverge_confirm = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        confirm.disabled(acting).on_click(
                            cx.listener(|this, _, window, cx| this.resolve_copy(window, cx)),
                        ),
                    )
                    .into_any_element(),
            );
        }
        out
    }

    pub(super) fn render_compare_tray(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let from = resolve_compare_from(snapshot, &node.id, &self.compare);
        let trunk_from = resolve_compare_from(snapshot, &node.id, &CompareMode::Trunk);
        let base_from = resolve_compare_from(snapshot, &node.id, &CompareMode::Base);
        let preset = |id: &'static str,
                      glyph: &'static str,
                      glyph_color: Hsla,
                      name: &'static str,
                      note: String,
                      selected: bool| {
            let mut row = h_flex()
                .id(id)
                .role(Role::ListBoxOption)
                .aria_label(name)
                .aria_description(note.clone())
                .aria_selected(selected)
                .tabbable_in(t.accent)
                .w_full()
                .h(px(26.))
                .gap(px(8.))
                .px(px(8.))
                .rounded(px(RADIUS_S))
                .text_size(px(TEXT_S))
                .cursor_pointer()
                .child(
                    div()
                        .w(px(12.))
                        .flex_shrink_0()
                        .font_family(t.mono.clone())
                        .text_color(glyph_color)
                        .child(glyph),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(t.text1)
                        .child(name),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(t.text3)
                        .child(truncated(note)),
                );
            row = if selected {
                row.bg(t.accent_dim)
            } else {
                row.hover(|style| style.bg(t.bg_hover))
            };
            row
        };
        let pick = |mode: CompareMode| {
            move |this: &mut Self,
                  _: &gpui::ClickEvent,
                  window: &mut Window,
                  cx: &mut Context<Self>| {
                this.set_compare(mode.clone(), cx);
                this.close_tray(window, cx);
            }
        };
        let mut presets = v_flex()
            .id("compare-presets")
            .role(Role::ListBox)
            .aria_label("Comparison preset")
            .mt(px(8.))
            .p(px(2.))
            .rounded(px(RADIUS_M))
            .border_1()
            .border_color(t.border2)
            .bg(t.bg1)
            .child(
                preset(
                    "compare-parent",
                    "·",
                    t.text3,
                    "Parent",
                    "what this change itself did".into(),
                    from.is_none(),
                )
                .on_click(cx.listener(pick(CompareMode::Parent))),
            );
        if let Some(trunk) = &trunk_from {
            presets = presets.child(
                preset(
                    "compare-trunk",
                    "◆",
                    t.text3,
                    "Trunk",
                    format!("everything between {} and here", short_id(trunk, 4)),
                    !matches!(self.compare, CompareMode::Change(_)) && from.as_ref() == Some(trunk),
                )
                .child(trunk_label(snapshot.trunk_bookmark.clone(), cx))
                .on_click(cx.listener(pick(CompareMode::Trunk))),
            );
        }
        if let Some(base) = base_from
            .as_ref()
            .filter(|base| Some(*base) != trunk_from.as_ref())
        {
            let kind = find_node(snapshot, base).map_or(NodeKind::Mutable, |n| n.kind);
            presets = presets.child(
                preset(
                    "compare-base",
                    kind_glyph(kind),
                    t.text2,
                    "Stack base",
                    format!(
                        "everything this stack changes up to here, from {}",
                        short_id(base, 4)
                    ),
                    self.compare == CompareMode::Base && from.as_ref() == Some(base),
                )
                .on_click(cx.listener(pick(CompareMode::Base))),
            );
        }
        let filter = self.dest_filter(window, cx);
        let list = self.dest_list(
            "Comparison base change",
            "No matching change",
            LIST_MAX_H,
            window,
            cx,
        );
        let close = self.cancel_button("Close", cx);
        self.tray(false, "Compare this change against another point", cx)
            .child(self.tray_title(
                &format!("Compare **{}**", short_id(&node.id, 4)),
                "pick what the diff is measured against — read-only, nothing is rewritten".into(),
                cx,
            ))
            .child(presets)
            .child(self.label("Or against any change", cx))
            .children(filter.map(|filter| filter.mb(px(4.))))
            .child(list)
            .child(self.confirm_row(
                "⌘-click a graph row to compare. Presets follow the selection. Moving the selection clears a picked change.".into(),
                vec![close],
                cx,
            ))
            .into_any_element()
    }

    pub(super) fn render_confirm_tray(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        confirm: Confirm,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = theme(cx);
        let acting = self.header.acting;
        let ids = self.header.selection();
        let sources = self.header.sources(confirm);
        let ranged = ids.len() > 1;
        let marks: Vec<_> = snapshot
            .bookmarks
            .iter()
            .filter(|b| b.is_local && sources.contains(&b.target))
            .map(|b| b.name.as_str())
            .collect();
        let names = marks.join(", ");
        let dependents = descendants_of(snapshot, &node.id);
        let descendants = dependents.iter().filter(|d| !ids.contains(&d.id)).count();
        let mut items: Vec<(String, bool)> = Vec::new();
        let mut combined = None;
        let (title, go, danger) = match confirm {
            Confirm::Parallelize => {
                items.push(("Each change starts from the same base. Any children outside the selection keep their dependencies. Overlapping edits may conflict.".into(), false));
                if !marks.is_empty() {
                    items.push((format!("Bookmarks ({names}) follow their changes."), false));
                }
                if sources.contains(&snapshot.working_copy) {
                    items.push((
                        "Your working copy will contain only its own edits above the shared base."
                            .into(),
                        false,
                    ));
                }
                (
                    self.tray_title(
                        &format!("Parallelize **{} changes**", ids.len()),
                        format!("{} → {}", node.id, ids[0]),
                        cx,
                    ),
                    btn(
                        "confirm-go",
                        if acting {
                            "Parallelizing…"
                        } else {
                            "Parallelize"
                        },
                    )
                    .primary(),
                    false,
                )
            }
            Confirm::Squash => {
                let target = if ranged {
                    node
                } else {
                    find_node(snapshot, node.parents.first()?)?
                };
                combined = Some(jiji_core::snapshot::squash_description(
                    std::iter::once(target.description.as_str()).chain(
                        sources
                            .iter()
                            .rev()
                            .filter_map(|id| find_node(snapshot, id))
                            .map(|n| n.description.as_str()),
                    ),
                ));
                let title = if ranged {
                    format!("Squash **{} changes** into **{}**", ids.len(), target.id)
                } else {
                    format!(
                        "Squash **{}** into its parent **{}**",
                        short_id(&node.id, 4),
                        short_id(&target.id, 4)
                    )
                };
                items.push((
                    format!(
                        "{} keeps its identity and takes the combined contents.",
                        target.id
                    ),
                    false,
                ));
                if !marks.is_empty() {
                    items.push((
                        format!(
                            "Bookmark{} {names} move{} to {}.",
                            if marks.len() == 1 { "" } else { "s" },
                            if marks.len() == 1 { "s" } else { "" },
                            target.id
                        ),
                        false,
                    ));
                }
                (
                    self.tray_title(
                        &title,
                        format!("“{}”", title_or_none(&target.description)),
                        cx,
                    ),
                    btn("confirm-go", if acting { "Squashing…" } else { "Squash" }).primary(),
                    false,
                )
            }
            Confirm::Abandon => {
                items.push((
                    "Removed from the graph. Undo restores the changes and their bookmarks.".into(),
                    false,
                ));
                if !marks.is_empty() {
                    items.push((
                        format!(
                            "Bookmark{} {names} will be deleted.",
                            if marks.len() == 1 { "" } else { "s" }
                        ),
                        false,
                    ));
                }
                let siblings = if ranged {
                    vec![]
                } else {
                    divergent_siblings(snapshot, node)
                };
                match siblings.as_slice() {
                    [] => {}
                    [only] => items.push((
                        format!(
                            "Only commit **{}** remains for **{}** — the divergence resolves.",
                            short_id(&only.commit_id, 8),
                            node.change_id
                        ),
                        false,
                    )),
                    many => items.push((
                        format!(
                            "{} other copies of **{}** stay divergent.",
                            many.len(),
                            node.change_id
                        ),
                        false,
                    )),
                }
                let title = if ranged {
                    self.tray_title(
                        &format!("Abandon **{} changes**", ids.len()),
                        format!("{} → {}", node.id, ids[0]),
                        cx,
                    )
                } else {
                    self.tray_title(
                        &format!("Abandon **{}**", short_id(&node.id, 4)),
                        format!("“{}”", title_or_none(&node.description)),
                        cx,
                    )
                };
                (
                    title,
                    btn(
                        "confirm-go",
                        if acting {
                            "Abandoning…"
                        } else if ranged {
                            "Abandon changes"
                        } else {
                            "Abandon change"
                        },
                    )
                    .danger_solid(),
                    true,
                )
            }
        };
        if confirm != Confirm::Parallelize {
            if snapshot.may_hide_descendants() {
                items.push((
                    "Any dependent changes rebase, including those outside this view.".into(),
                    false,
                ));
            } else if descendants > 0 {
                let verb = if descendants == 1 {
                    "rebases"
                } else {
                    "rebase"
                };
                items.push((
                    format!(
                        "{} {verb} onto the nearest remaining parent.",
                        counted(descendants, "descendant change")
                    ),
                    false,
                ));
            }
            if sources.contains(&snapshot.working_copy) {
                items.push((
                    "The working copy restarts on the nearest remaining parent.".into(),
                    false,
                ));
            } else if dependents.iter().any(|d| d.id == snapshot.working_copy) {
                items.push(("The working copy follows the rebase.".into(), false));
            }
        }
        let mut tray = self
            .tray(
                danger,
                match confirm {
                    Confirm::Parallelize => "Confirm parallelize",
                    Confirm::Squash => "Confirm squash",
                    Confirm::Abandon => "Confirm abandon",
                },
                cx,
            )
            .child(title)
            .child(self.consequences(items, cx));
        if let Some(combined) = combined {
            let empty = combined.is_empty();
            tray = tray.child(self.label("Resulting description", cx)).child(
                div()
                    .id("squash-description")
                    .role(Role::Label)
                    .aria_label("Resulting description")
                    .aria_value(combined.clone())
                    .px(px(12.))
                    .py(px(8.))
                    .max_h(px(120.))
                    .scroll_y()
                    .rounded(px(RADIUS_M))
                    .border_1()
                    .border_color(t.border2)
                    .bg(t.bg1)
                    .text_size(px(TEXT_S))
                    .line_height(gpui::relative(1.5))
                    .text_color(if empty { t.text3 } else { t.text2 })
                    .when(empty, |el| el.italic())
                    .debug_selector(|| "squash-description".into())
                    .child(if empty {
                        "(no description — describe it afterwards)".into_any_element()
                    } else {
                        selectable("squash-description-text", combined)
                            .wrap()
                            .into_any_element()
                    }),
            );
        }
        let buttons = vec![
            self.cancel_button("Cancel", cx),
            go.disabled(acting)
                .on_click(
                    cx.listener(move |this, _, window, cx| this.run_confirmed(confirm, window, cx)),
                )
                .into_any_element(),
        ];
        Some(
            tray.child(self.confirm_row("⌘↵ to confirm".into(), buttons, cx))
                .into_any_element(),
        )
    }

    /// Closing a tray or changing its inputs drops the task as well.
    fn start_check<Q, A>(
        &mut self,
        key: (String, Q),
        slot: fn(&mut super::HeaderState) -> &mut Option<PlanCheck<Q, A>>,
        delay: u64,
        run: fn(
            &dyn jiji_core::RepoBackend,
            &std::path::Path,
            &str,
            &Q,
        ) -> Result<A, jiji_core::BackendError>,
        cx: &mut Context<Self>,
    ) where
        Q: Clone + Send + 'static,
        A: Send + 'static,
    {
        let (op, request) = key.clone();
        let repo = self.snapshot.repo_path.clone();
        let host = self.app.read(cx).host.clone();
        let task = cx.spawn(async move |this, cx| {
            if delay > 0 {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(delay))
                    .await;
            }
            let answer = cx
                .background_spawn(async move {
                    run(
                        host.backend_for(&repo),
                        std::path::Path::new(&repo),
                        &op,
                        &request,
                    )
                    .map_err(|err| err.to_string())
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(check) = slot(&mut this.header) {
                    check.answer = Some(answer);
                    cx.notify();
                }
            });
        });
        *slot(&mut self.header) = Some(PlanCheck {
            key,
            answer: None,
            _task: task,
        });
    }

    pub(super) fn check_absorb(&mut self, id: String, cx: &mut Context<Self>) {
        self.start_check(
            (self.op_id(), id),
            |h| &mut h.absorb,
            0,
            |backend, path, op, id| backend.preview_absorb(path, id, op),
            cx,
        );
    }

    pub(in crate::views::workbench) fn absorb_preview(&self) -> Option<&AbsorbPreview> {
        self.header.absorb.as_ref()?.answer.as_ref()?.as_ref().ok()
    }

    pub(super) fn submit_absorb(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(plan) = self.absorb_preview().cloned() else { return };
        self.mutate_node(window, cx, move |backend, path, id| {
            backend.absorb_at_operation(path, id, Some(&plan))
        });
    }

    pub(super) fn render_absorb_tray(
        &self,
        node: &GraphNode,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let acting = self.header.acting;
        let mut items = Vec::new();
        let paths = |names: &[String], more| {
            let mut list = names.join(", ");
            if more > 0 {
                list.push_str(&format!(" and {more} more"));
            }
            list
        };
        match self.header.absorb.as_ref().and_then(|c| c.answer.as_ref()) {
            None => items.push((
                "Finding the ancestors that last edited these lines…".into(),
                false,
            )),
            Some(Err(error)) => items.push((error.clone(), true)),
            Some(Ok(plan)) => {
                for target in &plan.targets {
                    items.push((
                        format!(
                            "**{}** {} ← {}",
                            short_id(&target.id, 8),
                            title_or_none(&target.summary),
                            paths(&target.file_labels, target.more)
                        ),
                        false,
                    ));
                }
                if !plan.remaining.is_empty() {
                    items.push((
                        format!("Edits stay here in {}.", paths(&plan.remaining, plan.more)),
                        true,
                    ));
                } else if node.description.is_empty() {
                    items.push(("jj drops this change if it becomes empty.".into(), false));
                }
                items.push((
                    "Dependent changes rebase with their ancestors.".into(),
                    false,
                ));
            }
        }
        let ready = self.absorb_preview().is_some();
        let confirm = btn("confirm-go", if acting { "Absorbing…" } else { "Absorb" })
            .primary()
            .disabled(acting || !ready)
            .on_click(cx.listener(|this, _, window, cx| this.submit_absorb(window, cx)));
        self.tray(false, "Confirm absorb", cx)
            .child(self.tray_title(
                &format!("Absorb **{}** into ancestors", short_id(&node.id, 8)),
                title_or_none(&node.description).to_owned(),
                cx,
            ))
            .child(
                div()
                    .id("absorb-effects")
                    .max_h(px(175.))
                    .scroll_y()
                    .child(self.consequences(items, cx)),
            )
            .child(self.confirm_row(
                if ready {
                    "⌘↵ to confirm".into()
                } else {
                    String::new()
                },
                vec![self.cancel_button("Cancel", cx), confirm.into_any_element()],
                cx,
            ))
            .into_any_element()
    }

    fn check_rebase(&mut self, destinations: &[String], cx: &mut Context<Self>) {
        if destinations.is_empty() {
            self.header.rebase_check = None;
            return;
        }
        let key = (self.op_id(), self.header.rebase_request(destinations));
        if !self
            .header
            .rebase_check
            .as_ref()
            .is_some_and(|c| c.key == key)
        {
            self.start_check(
                key,
                |h| &mut h.rebase_check,
                160,
                |backend, path, op, request| backend.preview_rebase(path, op, request),
                cx,
            );
        }
    }

    // Insertion can rewrite other stacks that are invisible in this graph.
    pub(super) fn insertion_checked(&self, op: &str, request: &RebaseRequest) -> bool {
        self.header.rebase_check.as_ref().is_some_and(|check| {
            check.key.0 == op && &check.key.1 == request && matches!(check.answer, Some(Ok(_)))
        })
    }

    pub(super) fn render_rebase_tray(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let acting = self.header.acting;
        let mode = self.header.rebase_mode;
        let alone = mode != RebaseMode::Stack;
        let chosen = self.chosen_dests(cx);
        let selected = self.header.selection().len();
        let ranged = selected > 1;
        let unchanged = self.rebase_unchanged(node, &chosen);
        let active = if unchanged { &[][..] } else { &chosen[..] };
        self.check_rebase(active, cx);
        let dests: Vec<_> = active
            .iter()
            .filter_map(|id| find_node(snapshot, id))
            .collect();
        let check = self.header.rebase_check.as_ref();
        let verified = check.and_then(|c| c.answer.as_ref()?.as_ref().ok()?.as_ref());
        let mut descendants = descendants_of(snapshot, &node.id);
        descendants.retain(|d| !self.header.range.contains(&d.id));
        let count = verified.map_or(descendants.len(), |r| r.descendants);
        let wc_above = verified.map_or_else(
            || descendants.iter().any(|d| d.id == snapshot.working_copy),
            |r| r.includes_working_copy,
        );
        let filtered = snapshot.may_hide_descendants() && verified.is_none();
        let mut modes = if !descendants.is_empty() || snapshot.may_hide_descendants() {
            vec![
                Segment::text(
                    RebaseMode::Stack,
                    if snapshot.may_hide_descendants() {
                        "With descendants".to_owned()
                    } else {
                        format!("With {}", counted(descendants.len(), "descendant"))
                    },
                ),
                Segment::text(
                    RebaseMode::Only,
                    if ranged {
                        "Only selected"
                    } else {
                        "Only this change"
                    },
                ),
            ]
        } else {
            vec![Segment::text(
                if ranged {
                    RebaseMode::Only
                } else {
                    RebaseMode::Stack
                },
                "Onto",
            )]
        };
        modes.extend([
            Segment::text(RebaseMode::Before, "Insert before"),
            Segment::text(RebaseMode::After, "Insert after"),
        ]);
        let this = cx.entity().downgrade();
        let controls = h_flex()
            .mt(px(8.))
            .gap(px(8.))
            .flex_wrap()
            .child(segmented(
                "rebase-mode",
                "Rebase scope",
                modes,
                &mode,
                cx,
                move |mode, _, cx| {
                    let _ = this.update(cx, |this, cx| {
                        this.header.rebase_mode = *mode;
                        this.header.multi = !mode.inserts();
                        if mode.inserts() {
                            this.header.parents.clear();
                        }
                        this.drop_gone_picks();
                        cx.notify();
                    });
                },
            ))
            .children(self.dest_filter(window, cx));

        let mut items: Vec<(String, bool)> = Vec::new();
        if !dests.is_empty() {
            let onto = crate::logic::merge::list(
                &dests
                    .iter()
                    .map(|dest| {
                        format!(
                            "**{}** ~~\u{201c}{}\u{201d}~~",
                            short_id(&dest.id, 4),
                            title_or_none(&dest.description)
                        )
                    })
                    .collect::<Vec<_>>(),
            );
            let impact = if mode.inserts() {
                let mut impact = match mode {
                    RebaseMode::Before => " Rebase the destination on top.".to_owned(),
                    _ => " Rebase all its children on top.".to_owned(),
                };
                if let Some(check) = verified.filter(|c| c.descendants > 0) {
                    impact.push_str(&format!(
                        " This affects {} outside the selection.",
                        counted(check.descendants, "change")
                    ));
                }
                impact
            } else if filtered {
                if alone {
                    " Any descendants stay behind.".to_owned()
                } else {
                    " All descendants move too.".to_owned()
                }
            } else if count == 0 {
                String::new()
            } else {
                let hidden = count.saturating_sub(descendants.len());
                let detail = if hidden == 0 {
                    String::new()
                } else {
                    format!(" ({hidden} outside this view)")
                };
                let verb = if alone { "Reparent" } else { "Rebase" };
                format!(
                    " {verb} {}{detail}{}.",
                    counted(count, "descendant"),
                    if alone { " onto the old parents" } else { "" }
                )
            };
            let what = if ranged {
                "the selection"
            } else {
                "this change"
            };
            items.push((
                format!("Move {what} {} {onto}.{impact}", mode.preposition()),
                false,
            ));
            if node.parent_count > 1 && dests.len() == 1 && mode != RebaseMode::Before {
                items.push((
                    format!(
                        "Its {} parents are replaced by the destination — the merge is dissolved.",
                        node.parent_count
                    ),
                    false,
                ));
            }
            if self.header.selection().contains(&snapshot.working_copy) {
                items.push(("The working copy moves with it.".into(), false));
            } else if wc_above && (!alone || mode.inserts()) {
                items.push(("The working copy follows the rebase.".into(), false));
            } else if wc_above {
                items.push((
                    "The working copy stays behind with the reparented descendants.".into(),
                    false,
                ));
            }
            if let Some(check) = check {
                match &check.answer {
                    None => items.push(("Counting affected changes…".into(), false)),
                    Some(Err(err)) => items.push((format!("Preview unavailable. {err}"), true)),
                    Some(Ok(_)) => {}
                }
            }
        }
        let has_dest = !dests.is_empty()
            && (!mode.inserts()
                || self.insertion_checked(&self.op_id(), &self.header.rebase_request(&chosen)));
        let list = self.dest_list(
            "Rebase destination",
            "No matching destination",
            LIST_MAX_H,
            window,
            cx,
        );
        let buttons = vec![
            self.cancel_button("Cancel", cx),
            btn(
                "confirm-go",
                if acting {
                    "Rebasing…"
                } else if mode.inserts() {
                    "Insert here"
                } else if alone {
                    "Move here"
                } else {
                    "Rebase here"
                },
            )
            .primary()
            .disabled(acting || !has_dest)
            .on_click(cx.listener(|this, _, window, cx| this.submit_rebase(window, cx)))
            .into_any_element(),
        ];
        let title = if ranged {
            format!("Rebase **{selected} changes**")
        } else {
            format!("Rebase **{}**", short_id(&node.id, 4))
        };
        let mut tray = self
            .tray(
                false,
                if ranged {
                    "Rebase selected changes"
                } else {
                    "Rebase this change"
                },
                cx,
            )
            .child(self.tray_title(
                &title,
                format!("\u{201c}{}\u{201d}", title_or_none(&node.description)),
                cx,
            ))
            .child(controls)
            .child(self.label(
                if mode.inserts() {
                    "Destination"
                } else if chosen.len() > 1 {
                    "Destinations — the new parents, in order"
                } else {
                    "Destination — the new parent"
                },
                cx,
            ))
            .child(list);
        if !items.is_empty() {
            tray = tray.child(
                div()
                    .id("rebase-effects")
                    .max_h(px(110.))
                    .scroll_y()
                    .child(self.consequences(items, cx)),
            );
        }
        tray.child(self.confirm_row(
            if has_dest {
                "↵ to confirm"
            } else if mode.inserts() {
                "Pick one destination and review its dependent changes."
            } else if unchanged {
                "Already there, nothing to rebase — Space or ⌘-click adds a destination"
            } else {
                "Pick a destination with ↑↓ or a click. Space or ⌘-click adds another."
            }
            .into(),
            buttons,
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn render_bookmark_tray(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let acting = self.header.acting;
        let empty = self.header.bookmark_name.read(cx).text().trim().is_empty();
        let mut tray = self
            .tray(false, "Bookmark this change", cx)
            .child(self.tray_title(
                &format!("Bookmark **{}**", short_id(&node.id, 4)),
                format!("\u{201c}{}\u{201d}", title_or_none(&node.description)),
                cx,
            ))
            .child(
                h_flex()
                    .mt(px(8.))
                    .gap(px(8.))
                    .child(
                        field(&self.header.bookmark_name, window, cx)
                            .w(px(280.))
                            .font_family(t.mono.clone()),
                    )
                    .child(
                        btn(
                            "bookmark-create",
                            if acting { "Working…" } else { "Create" },
                        )
                        .primary()
                        .disabled(acting || empty)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.submit_create_bookmark(window, cx)
                        })),
                    ),
            );
        let movable: Vec<&BookmarkState> = snapshot
            .bookmarks
            .iter()
            .filter(|b| b.is_local && b.target != node.id)
            .collect();
        if !movable.is_empty() {
            let mut list = v_flex()
                .max_h(px(160.))
                .id("move-bookmarks")
                .role(Role::List)
                .aria_label("Move an existing bookmark here")
                .scroll_y();
            for (ix, mark) in movable.into_iter().enumerate() {
                let mut notes = Vec::new();
                match move_direction(snapshot, &mark.target, &node.id) {
                    Some(MoveDirection::Backwards) => notes.push("moves backwards".to_owned()),
                    Some(MoveDirection::Sideways) => notes.push("moves sideways".to_owned()),
                    _ => {}
                }
                if let Some(remote) = &mark.remote {
                    notes.push(format!("{remote} updates on push"));
                }
                let mut note = format!("from {}", short_id(&mark.target, 4));
                for extra in notes {
                    note.push_str(" · ");
                    note.push_str(&extra);
                }
                let name = mark.name.clone();
                let mut row = h_flex()
                    .id(("move-bookmark", ix))
                    .role(Role::Button)
                    .aria_label(format!("Move {} here", mark.name))
                    .aria_description(note.clone())
                    .w_full()
                    .h(px(26.))
                    .gap(px(8.))
                    .px(px(8.))
                    .rounded(px(RADIUS_S))
                    .text_size(px(TEXT_S))
                    .text_color(t.text2)
                    .child(icon(IconName::Bookmark, 10., t.text3))
                    .child(
                        div()
                            .min_w_0()
                            .font_family(t.mono.clone())
                            .child(truncated(mark.name.clone())),
                    );
                if mark.is_trunk {
                    row = row.child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(TEXT_XS))
                            .text_color(t.accent_strong)
                            .child("trunk"),
                    );
                }
                row = row.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(px(TEXT_XS))
                        .text_color(t.text3)
                        .child(truncated(note)),
                );
                if acting {
                    row = row.opacity(0.6);
                } else {
                    row = row
                        .tabbable(cx)
                        .cursor_pointer()
                        .hover(|style| style.bg(t.bg_hover).text_color(t.text1))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            let name = name.clone();
                            this.mutate_node(window, cx, move |backend, path, id| {
                                backend.move_bookmark(path, &name, id)
                            })
                        }));
                }
                list = list.child(row);
            }
            tray = tray
                .child(self.label("Or move an existing bookmark here", cx))
                .child(list);
        }
        let cancel = self.cancel_button("Cancel", cx);
        tray.child(self.confirm_row(
            "Bookmarks never rewrite changes; the operation log can restore them".into(),
            vec![cancel],
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn render_manage_tray(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        name: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = theme(cx);
        let mark = bookmarks_at(snapshot, &node.id)
            .into_iter()
            .find(|mark| mark.name == name)?;
        let acting = self.header.acting;
        let draft = self.header.rename.read(cx).text().trim().to_owned();
        let context = match &mark.remote {
            Some(remote) => format!("tracked on {remote} — {}", sync_label(mark.sync).0),
            None => "local-only bookmark".to_owned(),
        };
        let hint = match &mark.remote {
            Some(remote) => format!(
                "Renaming starts a local-only bookmark; deleting removes it from {remote} on the next push"
            ),
            None => "Only exists locally; the operation log can restore it".to_owned(),
        };
        let delete_name = mark.name.clone();
        let buttons = vec![
            btn("bookmark-delete", "Delete")
                .danger()
                .icon(IconName::Trash)
                .disabled(acting)
                .on_click(cx.listener(move |this, _, window, cx| {
                    let name = delete_name.clone();
                    this.mutate_node(window, cx, move |backend, path, _| {
                        backend.delete_bookmark(path, &name)
                    })
                }))
                .into_any_element(),
            self.cancel_button("Close", cx),
        ];
        Some(
            self.tray(false, format!("Manage bookmark {}", mark.name), cx)
                .child(self.tray_title(&format!("**{}**", mark.name), context, cx))
                .child(
                    h_flex()
                        .mt(px(8.))
                        .gap(px(8.))
                        .child(
                            field(&self.header.rename, window, cx)
                                .w(px(280.))
                                .font_family(t.mono.clone()),
                        )
                        .child(
                            btn(
                                "bookmark-rename",
                                if acting { "Working…" } else { "Rename" },
                            )
                            .primary()
                            .disabled(acting || draft.is_empty() || draft == mark.name)
                            .on_click(cx.listener(
                                |this, _, window, cx| this.submit_rename_bookmark(window, cx),
                            )),
                        ),
                )
                .child(self.confirm_row(hint, buttons, cx))
                .into_any_element(),
        )
    }
}
