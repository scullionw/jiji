//! The header's two bars: the title with its verbs, then the facts about
//! the change and the controls for how its diff is shown.

use gpui::{
    div, prelude::*, px, Anchor, AnyElement, Context, FontWeight, HighlightStyle, Hsla, Role,
    Window,
};
use jiji_core::snapshot::{BookmarkState, GraphNode, NodeKind, RepoSnapshot};

use super::{title_or_none, Confirm, Tray};
use crate::logic::graph::lane_of;
use crate::logic::inspect::{
    bookmarks_at, children_of, find_node, move_direction, resolve_compare_from, split_path,
    stack_position, summary_of, sync_label, ChangeActions, CompareMode, MoveDirection,
};
use crate::logic::merge::{can_merge, untouched_tag};
use crate::logic::pr::{pr_badge, pr_for_bookmark, PrTone};
use crate::logic::text::{counted, file_title, short_id};
use crate::theme::{theme, Theme, RADIUS_S, TEXT_HEAD, TEXT_M, TEXT_S, TEXT_XS, TOOLBAR_H};
use crate::ui::status_glyph;
use crate::ui::vertical_only;
use crate::ui::ScrollY as _;
use crate::ui::{
    btn, diffstat, file_icon, file_name, from_now, h_flex, icon, icon_btn, label_box, node_mark,
    popover, popover_layer, scrollbar, selectable, tag, text_width, tooltip, truncated, v_flex,
    IconName, Mark, Tabbable as _, Tabular as _, LABEL_H,
};
use crate::views::workbench::diffpane::FileTree;
use crate::views::workbench::diffpane::{TreeActivate, TreeDown, TreeEnd, TreeHome, TreeUp};
use crate::views::workbench::WorkbenchView;

/// The header gives way by the diff pane's width. At or under each of
/// these the meta bar drops, in turn: the parent and child jump links, the
/// stack note, then the commit id and author.
const RELATIONS_PANE: f32 = 1000.;
const STACK_NOTE_PANE: f32 = 880.;
const IDENTITY_PANE: f32 = 720.;
/// Panes wider than this always seat the verbs' labels; narrower ones only
/// while the title leaves room for them.
const VERB_LABELS_PANE: f32 = 880.;
/// Below this, keep the title and pencil in place and move the verbs
/// into More. A fully expanded graph can leave just 320 pt to its right.
const VERB_ICONS_PANE: f32 = 480.;
/// The title bar's labelled verbs plus everything else that is not the
/// title: padding, gaps, the pencil, the close button.
const VERBS_AND_CHROME: f32 = 440.;
const META_BAR_H: f32 = 30.;
/// The change's title: the largest type on the workbench.
const TITLE_SIZE: f32 = TEXT_HEAD + 1.;

impl WorkbenchView {
    fn stack_controls(&self, tree: FileTree) -> bool {
        let jump = !tree.visible() && self.diff.current().is_some_and(|d| d.files.len() > 1);
        self.diff_width < if jump { 680. } else { 510. }
    }

    pub(super) fn render_range_bar(
        &mut self,
        tree: FileTree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let ids = &self.header.range;
        let root = ids.last().unwrap();
        let span = format!("{} → {}", short_id(root, 8), short_id(&ids[0], 8));
        let from =
            crate::logic::inspect::range_compare_from(&self.snapshot, ids).unwrap_or_default();
        let enabled = self.range_enabled();
        let linear = enabled && self.linear_range();
        // Keep the selection and its actions together. In a narrow pane
        // the file menu and view controls share their own row.
        let stacked = self.stack_controls(tree);
        let full_span = (stacked && self.diff_width >= 604.)
            || (tree.visible() && self.diff_width >= 750.)
            || self.diff_width >= 940.;
        let short_span = tree.visible() && self.diff_width >= 680.;
        let title = h_flex()
            .h(px(TOOLBAR_H))
            .gap(px(6.))
            .pl(px(12.))
            .pr(px(8.))
            .child(icon(IconName::Stack, 14., t.accent_strong))
            .child(
                div()
                    .id("range-span")
                    .debug_selector(|| "range-span".into())
                    .font_weight(FontWeight::SEMIBOLD)
                    .role(Role::Heading)
                    .aria_level(1)
                    .aria_label(counted(ids.len(), "change"))
                    .child(if self.diff_width < 415. {
                        ids.len().to_string()
                    } else {
                        counted(ids.len(), "change")
                    })
                    .tooltip(tooltip(format!("Combined diff of {span} against {from}"))),
            )
            .when(full_span || short_span, |bar| {
                let span = if full_span {
                    span
                } else {
                    format!("{} → {}", short_id(root, 4), short_id(&ids[0], 4))
                };
                bar.child(
                    div()
                        .min_w_0()
                        .font_family(t.mono.clone())
                        .text_color(t.text3)
                        .child(truncated(span)),
                )
            })
            .child(div().flex_1())
            .when(
                self.snapshot.backend == "jj-lib" && self.diff_width > 520.,
                |bar| {
                    bar.child(
                        icon_btn("range-bisect", IconName::Search)
                            .size(24., 14.)
                            .tooltip("Bisect between the oldest and newest selected commits")
                            .on_click(|_, window, cx| {
                                crate::app::app(window, cx).update(cx, |m, cx| {
                                    m.send_intent(
                                        crate::app::UiIntent::Show(crate::app::Overlay::Bisect),
                                        cx,
                                    )
                                })
                            }),
                    )
                },
            )
            .when(
                self.snapshot.backend == "jj-lib" && self.diff_width > 480.,
                |row| {
                    row.child(
                        icon_btn("range-format", IconName::Terminal)
                            .size(24., 14.)
                            .disabled(!enabled)
                            .tooltip("Run formatters on selection and descendants")
                            .on_click(|_, window, cx| {
                                crate::app::app(window, cx).update(cx, |m, cx| {
                                    m.send_intent(
                                        crate::app::UiIntent::Show(crate::app::Overlay::Formatters),
                                        cx,
                                    )
                                })
                            }),
                    )
                },
            )
            .child(
                btn("range-rebase", "Rebase")
                    .small()
                    .disabled(!linear)
                    .tooltip("Move the selected changes together (R)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_tray(Tray::Rebase, window, cx)
                    })),
            )
            .child(
                if self.diff_width < 450. || (!stacked && self.diff_width < 650.) {
                    icon_btn("range-parallelize", IconName::Branch)
                        .size(24., 14.)
                        .disabled(!linear)
                        .tooltip("Parallelize the selected changes (P)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_tray(Tray::Confirm(Confirm::Parallelize), window, cx)
                        }))
                        .into_any_element()
                } else {
                    btn("range-parallelize", "Parallelize")
                        .small()
                        .disabled(!linear)
                        .tooltip("Put the selected changes side by side (P)")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_tray(Tray::Confirm(Confirm::Parallelize), window, cx)
                        }))
                        .into_any_element()
                },
            )
            .child(
                btn("range-squash", "Squash")
                    .small()
                    .disabled(!linear)
                    .tooltip("Combine a linear selection into its oldest change (S)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_tray(Tray::Confirm(Confirm::Squash), window, cx)
                    })),
            )
            .child(
                btn("range-abandon", "Abandon")
                    .small()
                    .danger()
                    .disabled(!enabled)
                    .tooltip("Review abandoning the selected changes (A)")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_tray(Tray::Confirm(Confirm::Abandon), window, cx)
                    })),
            );
        let controls = h_flex()
            .gap(px(4.))
            .when(!tree.visible(), |bar| {
                bar.children(self.render_files_menu(None, window, cx))
            })
            .when(stacked, |bar| {
                bar.h(px(META_BAR_H))
                    .px(px(8.))
                    .border_t_1()
                    .border_color(t.border2)
                    .child(div().flex_1())
            })
            .child(self.diff_toggles(tree, cx))
            .child(self.layout_toggle(cx));
        let close = icon_btn("range-close", IconName::Close)
            .size(24., 13.)
            .tooltip("Back to a single change (esc)")
            .on_click(cx.listener(|this, _, _, cx| {
                this.app.update(cx, |model, cx| {
                    model.select_node(model.ui().selected_node.clone(), cx)
                });
            }));
        let bar = v_flex().text_size(px(TEXT_S));
        if stacked {
            bar.child(title.child(close)).child(controls)
        } else {
            bar.child(title.child(controls).child(close))
        }
        .into_any_element()
    }

    pub(super) fn render_title_bar(
        &mut self,
        node: &GraphNode,
        avail: &ChangeActions,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let editing = self.header.tray == Tray::Edit;
        let acting = self.header.acting;
        let title = summary_of(&node.description).to_owned();
        // The verbs keep their names while the title fits beside them; in
        // a pane too narrow for both, the title wins and the verbs fall
        // back to their icons.
        // A non-empty mutable parent can offer both Edit and Split.
        let extra = if avail.edit && avail.split { 74. } else { 0. };
        let labelled = self.diff_width > VERB_LABELS_PANE + extra
            || if title.is_empty() {
                self.diff_width >= 600. + extra
            } else {
                text_width(&title, TITLE_SIZE, FontWeight::SEMIBOLD, window)
                    + VERBS_AND_CHROME
                    + extra
                    <= self.diff_width
            };
        let has_body = node
            .description
            .split_once('\n')
            .is_some_and(|(_, rest)| !rest.trim().is_empty());
        let has_draft = self
            .app
            .read(cx)
            .draft_for(&self.snapshot.repo_path, &node.id, &node.description)
            .is_some();
        let mut bar = h_flex()
            .h(px(TOOLBAR_H))
            .min_w_0()
            .gap(px(8.))
            .pl(px(13.))
            .pr(px(8.))
            .border_b_1()
            .border_color(t.border2);
        bar = bar.child(self.title_mark(node, cx));
        if title.is_empty() {
            // A single labelled action reads better than a clipped
            // placeholder beside a second invitation to describe.
            let compact = self.diff_width < 640. + extra;
            let mut undescribed = h_flex()
                .min_w_0()
                .gap(px(8.))
                .text_size(px(TEXT_HEAD))
                .italic()
                .text_color(t.text3)
                .when(!compact || !avail.describe, |el| {
                    el.child(div().min_w_0().child(truncated("No description yet")))
                });
            if avail.describe {
                undescribed = undescribed.child(
                    div().not_italic().child(
                        btn(
                            "describe",
                            if has_draft {
                                "Resume draft"
                            } else if compact {
                                "Add description"
                            } else {
                                "Describe"
                            },
                        )
                        .small()
                        .icon(IconName::Edit)
                        .on_click(cx.listener(|this, _, window, cx| this.open_editor(window, cx))),
                    ),
                );
            } else {
                undescribed = undescribed.child(
                    div()
                        .not_italic()
                        .font_family(t.mono.clone())
                        .text_size(px(TEXT_S))
                        .child("jj describe"),
                );
            }
            bar = bar.child(undescribed);
        } else {
            bar = bar.child(
                div()
                    .id("change-title")
                    .role(Role::Heading)
                    .aria_level(1)
                    .aria_label(title.clone())
                    .min_w_0()
                    .text_size(px(TITLE_SIZE))
                    .font_weight(FontWeight::SEMIBOLD)
                    .tooltip(tooltip(title.clone()))
                    .debug_selector(|| "change-title".into())
                    .child(selectable("title", title)),
            );
            if has_body {
                let open = self.header.body_open;
                bar = bar.child(
                    icon_btn(
                        "disclose-body",
                        if open {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        },
                    )
                    .size(22., 13.)
                    .label("Full description")
                    .expanded(open)
                    .tooltip(if open {
                        "Hide full description"
                    } else {
                        "Show full description"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.header.body_open = !this.header.body_open;
                        cx.notify();
                    })),
                );
            }
            if avail.describe && !editing {
                bar = bar.child(
                    icon_btn("edit-description", IconName::Edit)
                        .size(22., 12.)
                        .color(if has_draft { t.warn } else { t.text3 })
                        .tooltip(if has_draft {
                            "Edit description (unsaved draft)"
                        } else {
                            "Edit description"
                        })
                        .on_click(cx.listener(|this, _, window, cx| this.open_editor(window, cx))),
                );
            }
        }
        bar = bar.child(div().flex_1());
        if !editing && self.diff_width < VERB_ICONS_PANE {
            bar = bar.child(self.render_more_menu(avail, false, cx));
        } else if !editing {
            let action =
                |id: &'static str, label: &'static str, glyph: IconName, tip: &'static str| {
                    btn(id, if labelled { label } else { "" })
                        .ghost()
                        .icon(glyph)
                        .disabled(acting)
                        .tooltip(tip)
                };
            let mut actions = h_flex().flex_shrink_0().gap(px(1.)).child(
                action(
                    "action-new",
                    "New",
                    IconName::Plus,
                    "Start a new change on top of this one (jj new)",
                )
                .on_click(cx.listener(Self::new_child)),
            );
            if avail.edit {
                actions = actions.child(
                    action(
                        "action-edit",
                        "Edit",
                        IconName::AtSign,
                        "Make this the working copy (jj edit)",
                    )
                    .on_click(cx.listener(Self::make_working_copy)),
                );
            }
            if avail.split {
                let open = self.header.tray == Tray::Split;
                actions = actions.child(
                    btn("action-split", if labelled { "Split" } else { "" })
                        .ghost()
                        .icon(IconName::Split)
                        .disabled(acting)
                        .on(open)
                        .expanded(open)
                        .tooltip(format!(
                            "Split this change by file, hunk or line ({})",
                            crate::shortcuts::display(cx, "X")
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_tray(Tray::Split, window, cx)
                        })),
                );
            }
            actions = actions
                .child(
                    action(
                        "action-bookmark",
                        "Bookmark",
                        IconName::Bookmark,
                        "Create or move a bookmark onto this change (jj bookmark)",
                    )
                    .on(self.header.tray == Tray::Bookmark)
                    .expanded(self.header.tray == Tray::Bookmark)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.toggle_tray(Tray::Bookmark, window, cx)
                    })),
                )
                .child(self.render_more_menu(avail, labelled, cx));
            bar = bar.child(actions);
        }
        bar.child(
            icon_btn("close-change", IconName::Close)
                .size(24., 13.)
                .label("Clear selection")
                .tooltip("Close (esc)")
                .on_click(cx.listener(|this, _, _, cx| {
                    this.app.update(cx, |model, cx| model.select_node(None, cx));
                })),
        )
    }

    /// The change's own mark from the graph, filled in as it is there:
    /// the header names the station the map has selected.
    fn title_mark(&self, node: &GraphNode, cx: &Context<Self>) -> impl IntoElement {
        let t = theme(cx);
        let (kind, color) = match crate::ui::mark_for(&self.snapshot, &node.id, &t) {
            Some((Mark::Station { .. }, hue)) => (Mark::Station { filled: true }, hue),
            Some(mark) => mark,
            None => (Mark::Station { filled: true }, t.accent),
        };
        div()
            .flex_shrink_0()
            .w(px(14.))
            .flex()
            .justify_center()
            .child(node_mark(kind, color, 12.))
    }

    fn new_child(&mut self, _: &gpui::ClickEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.header.more.close(window, cx);
        self.mutate_node(window, cx, |backend, path, id| backend.new_change(path, id))
    }

    fn make_working_copy(
        &mut self,
        _: &gpui::ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.header.more.close(window, cx);
        self.mutate_node(window, cx, |backend, path, id| {
            backend.edit_change(path, id)
        })
    }

    fn render_more_menu(
        &mut self,
        avail: &ChangeActions,
        labelled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let open = self.header.more.is_open();
        let acting = self.header.acting;
        let anchor = div()
            .relative()
            .debug_selector(|| "action-more".into())
            .child(
                btn("action-more", if labelled { "More" } else { "" })
                    .ghost()
                    .on(open)
                    .expanded(open)
                    .disabled(acting)
                    .tooltip("More change actions")
                    .trailing(if labelled {
                        icon(IconName::ChevronDown, 12., t.text3)
                    } else {
                        icon(IconName::Ellipsis, 15., t.text2)
                    })
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.header.more.toggle(window, cx);
                        cx.notify();
                    })),
            );
        if !open {
            return anchor;
        }
        let item = |id: &'static str,
                    glyph: IconName,
                    label: &'static str,
                    command: &'static str,
                    armed: bool,
                    danger: bool| {
            let fg = if danger { t.danger } else { t.text1 };
            let hover = if danger { t.danger_dim } else { t.bg_hover };
            let mut row = h_flex()
                .id(id)
                .role(Role::MenuItem)
                .aria_label(label.trim_end_matches('…'))
                .tabbable_in(t.accent)
                .h(px(28.))
                .gap(px(8.))
                .px(px(8.))
                .rounded(px(RADIUS_S))
                .text_size(px(TEXT_M))
                .text_color(fg)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .child(icon(glyph, 14., if danger { t.danger } else { t.text3 }))
                .child(div().flex_1().child(label))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(t.mono.clone())
                        .text_size(px(TEXT_XS))
                        .text_color(t.text3)
                        .child(command),
                );
            if armed {
                row = row.bg(hover);
            }
            row
        };
        let tray = self.header.tray.clone();
        let evolution_open = self
            .app
            .read(cx)
            .ui()
            .evolution
            .as_deref()
            .is_some_and(|id| Some(id) == self.header.node.as_deref());
        let mut panel = popover(cx).w(px(248.)).p(px(4.)).flex().flex_col();
        let open_tray = |tray: Tray| {
            move |this: &mut Self,
                  _: &gpui::ClickEvent,
                  window: &mut Window,
                  cx: &mut Context<Self>| {
                this.header.more.close(window, cx);
                this.toggle_tray(tray.clone(), window, cx);
            }
        };
        if self.diff_width < VERB_ICONS_PANE {
            panel = panel.child(
                item(
                    "more-new",
                    IconName::Plus,
                    "New change",
                    "jj new",
                    false,
                    false,
                )
                .on_click(cx.listener(Self::new_child)),
            );
            if avail.edit {
                panel = panel.child(
                    item(
                        "more-edit",
                        IconName::AtSign,
                        "Edit change",
                        "jj edit",
                        false,
                        false,
                    )
                    .on_click(cx.listener(Self::make_working_copy)),
                );
            }
            panel = panel
                .child(
                    item(
                        "more-bookmark",
                        IconName::Bookmark,
                        "Bookmark…",
                        "jj bookmark",
                        tray == Tray::Bookmark,
                        false,
                    )
                    .debug_selector(|| "more-bookmark".into())
                    .on_click(cx.listener(open_tray(Tray::Bookmark))),
                )
                .child(crate::ui::separator(cx));
        }
        if self.header_node().is_some_and(can_merge) {
            panel = panel.child(
                item(
                    "more-merge",
                    IconName::GitMerge,
                    "New merge change…",
                    "jj new A B",
                    tray == Tray::Merge,
                    false,
                )
                .tooltip(tooltip(
                    "Start a change with this one and others as its parents (jj new A B)",
                ))
                .debug_selector(|| "more-merge".into())
                .on_click(cx.listener(open_tray(Tray::Merge))),
            );
        }
        if avail.rebase {
            panel = panel.child(
                item(
                    "more-rebase",
                    IconName::Rebase,
                    "Rebase…",
                    "jj rebase",
                    tray == Tray::Rebase,
                    false,
                )
                .tooltip(tooltip(
                    "Move this change onto a different parent (jj rebase)",
                ))
                .on_click(cx.listener(open_tray(Tray::Rebase))),
            );
        }
        if avail.split && self.diff_width < VERB_ICONS_PANE {
            panel = panel.child(
                item("more-split", IconName::Split, "Split…", "jj split", tray == Tray::Split, false)
                    .debug_selector(|| "more-split".into())
                    .tooltip(tooltip(
                        "Split this change in two, or move files into another change (jj split / jj squash --into)",
                    ))
                    .on_click(cx.listener(open_tray(Tray::Split))),
            );
        }
        if avail.squash {
            panel = panel.child(
                item(
                    "more-squash",
                    IconName::Squash,
                    "Squash into parent…",
                    "jj squash",
                    tray == Tray::Confirm(Confirm::Squash),
                    false,
                )
                .tooltip(tooltip(
                    "Move this change's content into its parent (jj squash)",
                ))
                .on_click(cx.listener(open_tray(Tray::Confirm(Confirm::Squash)))),
            );
        }
        panel = panel.child(
            item("more-evolog", IconName::Operations, "Evolution", "jj evolog", evolution_open, false)
                .tooltip(tooltip(
                    "How this change was rewritten over time (jj evolog) — a scrubbable timeline of its versions",
                ))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.header.more.close(window, cx);
                    let Some(id) = this.header.node.clone() else {
                        return;
                    };
                    this.app.update(cx, |model, cx| {
                        if evolution_open {
                            model.close_evolution(cx)
                        } else {
                            model.open_evolution(id, cx)
                        }
                    });
                    cx.notify();
                })),
        );
        if avail.abandon {
            panel = panel.child(crate::ui::separator(cx)).child(
                item(
                    "more-abandon",
                    IconName::Trash,
                    "Abandon…",
                    "jj abandon",
                    tray == Tray::Confirm(Confirm::Abandon),
                    true,
                )
                .tooltip(tooltip("Abandon this change (jj abandon)"))
                .on_click(cx.listener(open_tray(Tray::Confirm(Confirm::Abandon)))),
            );
        }
        anchor.child(popover_layer(
            Anchor::TopRight,
            30.,
            self.header
                .more
                .panel("more-menu", Role::Menu, "More change actions", panel),
            cx.listener(|this, _, window, cx| {
                this.header.more.close(window, cx);
                cx.notify();
            }),
        ))
    }

    pub(super) fn compare_label(&self, snapshot: &RepoSnapshot, from: Option<&str>) -> String {
        match (from, &self.compare) {
            (None, _) => "vs parent".into(),
            (Some(_), CompareMode::Trunk) => format!(
                "vs {}",
                if snapshot.trunk_bookmark.is_empty() {
                    "trunk"
                } else {
                    &snapshot.trunk_bookmark
                }
            ),
            (Some(_), CompareMode::Base) => "vs stack base".into(),
            (Some(from), _) => format!("vs {}", short_id(from, 4)),
        }
    }

    pub(super) fn compare_note(&self, snapshot: &RepoSnapshot, node: &GraphNode) -> Option<String> {
        let from = resolve_compare_from(snapshot, &node.id, &self.compare)?;
        if find_node(snapshot, &from).is_some_and(|other| other.change_id == node.change_id) {
            return Some("Comparing the two copies’ edits on the selected copy’s parents.".into());
        }
        match move_direction(snapshot, &from, &node.id)? {
            MoveDirection::Backwards => Some(format!(
                "Comparing against a descendant — the diff reads in reverse: what going back to {} would undo.",
                short_id(&node.id, 4)
            )),
            MoveDirection::Sideways => Some(
                "Comparing across branches — everything that differs between the two trees.".into(),
            ),
            MoveDirection::Forward => None,
        }
    }

    pub(super) fn render_meta_bar(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        tree: FileTree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let mono = t.mono.clone();
        // Make room for the whole identity before allowing optional
        // facts. With a narrow split, controls get a line of their own.
        let stacked = self.stack_controls(tree);
        let tagged = if node.kind == NodeKind::Mutable {
            0.
        } else {
            96.
        };
        let pane = self.diff_width - tagged;
        let bookmarks = bookmarks_at(snapshot, &node.id);
        let (relations, stack_note, identity) = (
            pane > RELATIONS_PANE,
            pane > STACK_NOTE_PANE && (bookmarks.is_empty() || pane > 1240.),
            pane > IDENTITY_PANE || stacked,
        );
        // The change's line, when it rides one: its id and its stack note
        // wear the hue the graph draws it in.
        let line = stack_position(snapshot, &node.id)
            .map(|position| t.lane(lane_of(snapshot, &position.workstream.id).unwrap_or(0)))
            .filter(|_| node.kind != NodeKind::Immutable);
        // The facts read in groups — who it is, who made it when, what
        // state it is in, where it sits.
        let mut who: Vec<AnyElement> = Vec::new();
        let mut when: Vec<AnyElement> = Vec::new();
        let mut state: Vec<AnyElement> = Vec::new();
        let mut place: Vec<AnyElement> = Vec::new();
        if node.is_divergent {
            who.push(
                h_flex()
                    .id("fact-ids")
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_color(t.danger)
                    .tooltip(tooltip(
                        "Divergent change: several visible commits share this change id",
                    ))
                    .debug_selector(|| "change-id".into())
                    .child(selectable("change-id", node.change_id.clone()))
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("??"))
                    .into_any_element(),
            );
            // A divergent copy is told apart by its commit id, so this one
            // stays at every width.
            who.push(
                div()
                    .id("fact-commit")
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .tooltip(tooltip("This copy's commit id"))
                    .debug_selector(|| "commit-id".into())
                    .child(selectable("commit-id", node.commit_id.clone()))
                    .into_any_element(),
            );
        } else {
            // The typed part of the id carries the weight, in its line's
            // hue, as jj prints it.
            let prefix = short_id(&node.id, 2).len();
            who.push(
                div()
                    .id("fact-ids")
                    .flex_shrink_0()
                    .font_family(mono.clone())
                    .text_color(t.text2)
                    .tooltip(tooltip("Change id"))
                    .debug_selector(|| "change-id".into())
                    .child(selectable("change-id", node.id.clone()).highlights([(
                        0..prefix,
                        HighlightStyle {
                            font_weight: Some(FontWeight::BOLD),
                            color: Some(line.unwrap_or(t.text1)),
                            ..Default::default()
                        },
                    )]))
                    .into_any_element(),
            );
            let room_for_commit = if stacked {
                pane >= 300.
            } else {
                tree.visible() || bookmarks.is_empty() || pane > 1000.
            };
            if identity && room_for_commit {
                who.push(
                    div()
                        .id("fact-commit")
                        .flex_shrink_0()
                        .font_family(mono.clone())
                        .tooltip(tooltip(format!("Commit id {}", node.commit_id)))
                        .debug_selector(|| "commit-id".into())
                        .child(selectable(
                            "commit-id",
                            short_id(&node.commit_id, 8).to_owned(),
                        ))
                        .into_any_element(),
                );
            }
        }
        match node.kind {
            NodeKind::WorkingCopy => {
                who.push(tag("working copy", t.working_copy).into_any_element())
            }
            // Immutable only because someone else's branch builds on it:
            // the tag says why, since nothing else here would.
            NodeKind::Immutable if node.held => who.push(
                tag("immutable", t.text3)
                    .id("change-held")
                    .debug_selector(|| "change-held".into())
                    .tooltip(tooltip(
                        "Immutable to jj while a branch that is not a bookmark here builds on \
                         it. It is still part of your stack: Publish and Land work as usual. \
                         Taking that branch's pull request over (Take over, on its row in \
                         Publish) makes this change editable again: the branch is then a \
                         bookmark of yours, and its pull request a part of this stack to \
                         publish and land",
                    ))
                    .into_any_element(),
            ),
            NodeKind::Immutable => who.push(tag("immutable", t.text3).into_any_element()),
            NodeKind::Mutable => {}
        }
        if identity {
            when.push(
                h_flex()
                    .flex_shrink_0()
                    .gap(px(6.))
                    .child(crate::ui::monogram(
                        &node.author,
                        &crate::ui::initials(&node.author),
                        18.,
                        true,
                        cx,
                    ))
                    .child(
                        div()
                            .max_w(px(if stacked { 84. } else { 132. }))
                            .text_color(t.text2)
                            .child(truncated(node.author.clone())),
                    )
                    .into_any_element(),
            );
        }
        when.push(
            div()
                .id("fact-age")
                .flex_shrink_0()
                .tooltip(tooltip(format!(
                    "{} · {}",
                    node.author,
                    crate::ui::absolute_time(&node.timestamp)
                )))
                .child(if stacked || !bookmarks.is_empty() {
                    crate::ui::short_age(&node.timestamp)
                } else {
                    from_now(&node.timestamp)
                })
                .into_any_element(),
        );
        // "empty", or "merge" for a merge nobody had to touch.
        if let Some(tag) = untouched_tag(node) {
            state.push(
                div()
                    .flex_shrink_0()
                    .debug_selector(move || format!("fact-{tag}"))
                    .child(tag)
                    .into_any_element(),
            );
        }
        if node.has_conflict {
            state.push(
                label_box(t.danger, Theme::fade(t.danger, 0.42))
                    .gap(px(4.))
                    .child(icon(IconName::Conflicts, 11., t.danger))
                    .child("conflicts")
                    .into_any_element(),
            );
        }
        let prs = self.app.read(cx).forge.prs.clone();
        for (ix, mark) in bookmarks.into_iter().enumerate() {
            state.extend(self.bookmark_facts(mark, ix, prs.as_deref(), cx));
        }
        if let Some(position) = stack_position(snapshot, &node.id).filter(|_| stack_note) {
            let (at, of) = (position.index + 1, position.workstream.node_ids.len());
            let title = position.workstream.title.clone();
            // The workstream's lane hue, so the note reads as the lane it
            // names in the graph.
            let hue = t.lane(lane_of(snapshot, &position.workstream.id).unwrap_or(0));
            place.push(
                h_flex()
                    .id("fact-stack")
                    .flex_shrink_0()
                    .gap(px(5.))
                    .max_w(px(300.))
                    .tooltip(tooltip(format!("{at} of {of} in \u{201c}{title}\u{201d}")))
                    .child(crate::ui::station(hue, 9.))
                    .child(
                        div()
                            .flex_shrink_0()
                            .tabular()
                            .child(format!("{at} of {of} in")),
                    )
                    .child(div().min_w_0().text_color(t.text2).child(truncated(title)))
                    .into_any_element(),
            );
        }
        let relation = |key: usize, id: &str, role: &'static str, glyph: IconName| {
            let description = find_node(snapshot, id)
                .map(|n| summary_of(&n.description).to_owned())
                .filter(|title| !title.is_empty());
            let tip = match description {
                Some(description) => format!("Go to {role} {id} — {description}"),
                None => format!("Go to {role} {id}"),
            };
            let target = id.to_owned();
            h_flex()
                .id(("relation", key))
                .role(Role::Button)
                .aria_label(tip.clone())
                .tabbable_in(t.accent)
                .flex_shrink_0()
                .gap(px(2.))
                .h(px(20.))
                .px(px(4.))
                .rounded(px(RADIUS_S))
                .text_size(px(TEXT_XS))
                .cursor_pointer()
                .hover(|style| style.bg(t.bg_hover))
                .tooltip(tooltip(tip))
                .on_click(cx.listener(move |this, _, _, cx| this.jump_to(target.clone(), cx)))
                .child(icon(glyph, 10., t.text3))
                .child(
                    div()
                        .font_family(mono.clone())
                        .text_color(t.text2)
                        .child(short_id(id, 4).to_owned()),
                )
                .into_any_element()
        };
        if relations {
            let mut key = 0;
            for child in children_of(snapshot, &node.id) {
                place.push(relation(key, &child.id, "child", IconName::ArrowUp));
                key += 1;
            }
            for parent in &node.parents {
                place.push(relation(key, parent, "parent", IconName::ArrowDown));
                key += 1;
            }
        }

        // Let whole badges move down instead of cutting a PR or a CI
        // button in half. Bound unusually large sets of refs to three lines.
        let facts = h_flex()
            .id("change-facts")
            .flex_wrap()
            .gap_x(px(8.))
            .gap_y(px(5.))
            .max_h(px(70.))
            .scroll_y()
            .track_scroll(&self.header.facts_scroll)
            .children(who)
            .children(when)
            .children(state)
            .children(place);
        let facts = div()
            .relative()
            .min_w_0()
            .when(!stacked, |el| el.flex_1())
            .child(facts)
            .child(scrollbar("facts-scroll", &self.header.facts_scroll));
        let controls = self.render_view_controls(snapshot, node, tree, window, cx);
        let bar = if stacked {
            v_flex().gap(px(5.))
        } else {
            h_flex().gap(px(10.))
        };
        bar.min_h(px(META_BAR_H))
            .min_w_0()
            .py(px(2.))
            .pl(px(14.))
            .pr(px(8.))
            .text_size(px(TEXT_S))
            .text_color(t.text3)
            .child(facts)
            .child(controls)
    }

    /// A bookmark on this change: its chip (click to rename or delete a
    /// local one), then its pull request and the CI re-run when one
    /// applies.
    pub(super) fn bookmark_facts(
        &mut self,
        mark: &BookmarkState,
        key: usize,
        prs: Option<&jiji_forge::RepoPrState>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let t = theme(cx);
        let (sync_text, tone) = sync_label(mark.sync);
        let full = match &mark.remote {
            Some(remote) => format!("{}@{remote}", mark.name),
            None => mark.name.clone(),
        };
        let manageable = mark.is_local && !mark.is_trunk;
        let armed = self.header.tray == Tray::Manage(mark.name.clone());
        let (ink, line) = if mark.is_trunk {
            (t.accent_strong, Theme::fade(t.accent, 0.5))
        } else if armed {
            (t.text1, t.accent)
        } else {
            (t.text2, t.border1)
        };
        let mut chip = label_box(ink, line)
            .id(("bookmark-chip", key))
            .gap(px(5.))
            .font_family(t.mono.clone())
            .on_mouse_down(
                gpui::MouseButton::Right,
                crate::views::menu::bookmark_menu(mark.name.clone(), mark.remote.clone()),
            )
            .child(div().max_w(px(180.)).child(truncated(mark.name.clone())))
            .child(
                div()
                    .font_family(crate::theme::FONT_UI)
                    .text_color(t.tone(tone))
                    .child(sync_text),
            );
        chip = if manageable {
            let name = mark.name.clone();
            chip.role(Role::Button)
                .aria_label(format!("Bookmark {full}, {sync_text}"))
                .aria_description("Rename or delete")
                .aria_expanded(armed)
                .tabbable(cx)
                .cursor_pointer()
                .hover(|style| style.bg(t.bg_hover))
                .tooltip(tooltip(format!("{full} — {sync_text} · rename or delete")))
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.toggle_tray(Tray::Manage(name.clone()), window, cx)
                }))
        } else {
            chip.role(Role::Label)
                .aria_value(format!("Bookmark {full}, {sync_text}"))
                .tooltip(tooltip(format!("{full} — {sync_text}")))
        };
        let mut out = vec![chip.into_any_element()];
        let Some(pr) = pr_for_bookmark(mark, prs) else {
            return out;
        };
        // The bookmark's pull request: a one-click route to GitHub, wearing
        // the same state the graph badge shows.
        let badge = pr_badge(pr);
        let fg = match badge.tone {
            PrTone::Open => t.ok,
            PrTone::Draft => t.text3,
            PrTone::Merged => t.accent_strong,
            PrTone::Closed => t.danger,
        };
        let mut pr_chip = label_box(fg, Theme::fade(fg, 0.42))
            .id(("pr-chip", key))
            .role(Role::Button)
            .aria_label(format!("{}, {}", badge.title, badge.tone.word()))
            .aria_description("Show checks")
            .tabbable(cx)
            .gap(px(4.))
            .cursor_pointer()
            .hover(|style| style.bg(t.bg_hover))
            .tooltip(tooltip(format!(
                "{} · show checks",
                badge.title
            )))
            .on_click(crate::views::feedback::show(pr.number))
            .on_mouse_down(
                gpui::MouseButton::Right,
                crate::views::menu::pr_menu(pr.number),
            )
            .child(div().font_family(t.mono.clone()).child(badge.label.clone()))
            .child(badge.tone.word());
        for glyph in [badge.review, badge.checks].into_iter().flatten() {
            pr_chip = pr_chip.child(div().text_color(t.tone(glyph.tone)).child(glyph.glyph));
        }
        out.push(pr_chip.into_any_element());
        if crate::logic::menu::can_rerun(pr) {
            // A failing PR offers the way back to green: ask GitHub
            // Actions to re-run only the failed jobs.
            let number = pr.number;
            let mine = self
                .header
                .rerun
                .as_ref()
                .filter(|(asked, _, _)| *asked == number);
            let busy = mine.is_some_and(|(_, busy, _)| *busy);
            let label = match mine {
                Some((_, true, _)) => "Re-running…",
                Some(_) => "CI re-run requested",
                None => "Re-run failed CI",
            };
            let tip = mine
                .and_then(|(_, _, note)| note.clone())
                .unwrap_or_else(|| format!("Re-run the failed GitHub Actions jobs on #{number}"));
            let mut rerun = div()
                .id(("rerun-ci", key))
                .role(Role::Button)
                .aria_label(label)
                .aria_description(tip.clone())
                .flex_shrink_0()
                .h(px(LABEL_H))
                .px(px(5.))
                .rounded(px(RADIUS_S))
                .text_size(px(TEXT_XS))
                .text_color(t.accent_strong)
                .tooltip(tooltip(tip))
                .child(label);
            if !busy {
                rerun = rerun
                    .tabbable(cx)
                    .cursor_pointer()
                    .hover(|style| style.bg(t.accent_dim))
                    .on_click(cx.listener(move |this, _, _, cx| this.rerun_ci(number, cx)));
            }
            out.push(rerun.into_any_element());
        }
        out
    }

    pub(super) fn render_find_row(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        tree: FileTree,
        find: AnyElement,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let count = self.header.range.len();
        let width = self.diff_width;
        let mut row = h_flex()
            .h(px(if count > 0 { TOOLBAR_H } else { META_BAR_H }))
            .px(px(8.))
            .gap(px(10.))
            .text_size(px(TEXT_S))
            .when(count > 0 && width >= 590., |bar| {
                bar.child(
                    div()
                        .flex_shrink_0()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(counted(count, "change")),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(div().max_w(px(460.)).child(find)),
            );
        if count == 0 && width >= if tree.visible() { 560. } else { 720. } {
            row = row.child(self.render_view_controls(snapshot, node, tree, window, cx));
        } else if width >= 470. {
            row = row
                .child(self.diff_toggles(tree, cx))
                .child(self.layout_toggle(cx));
        }
        row
    }

    fn render_view_controls(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        tree: FileTree,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let t = theme(cx);
        let from = resolve_compare_from(snapshot, &node.id, &self.compare);
        let comparing = from.is_some();
        let tip = match &from {
            Some(from) => format!(
                "Comparing against {from} \u{201c}{}\u{201d} — click to change",
                find_node(snapshot, from).map_or("no description", |n| title_or_none(&n.description))
            ),
            None => "Compare against trunk, the stack base, or any change — or ⌘-click a row in the graph"
                .to_owned(),
        };
        let fg = if comparing { t.accent_strong } else { t.text2 };
        let mut compare = h_flex().flex_shrink_0().child({
            let mut chip = h_flex()
                .id("compare-chip")
                .role(Role::Button)
                .aria_label(format!(
                    "Compare: {}",
                    self.compare_label(snapshot, from.as_deref())
                ))
                .aria_description(tip.clone())
                .aria_expanded(self.header.tray == Tray::Compare)
                .tabbable(cx)
                .gap(px(5.))
                .h(px(22.))
                .px(px(7.))
                .rounded(px(RADIUS_S))
                .text_color(fg)
                .cursor_pointer()
                .tooltip(tooltip(tip))
                .on_click(
                    cx.listener(|this, _, window, cx| this.toggle_tray(Tray::Compare, window, cx)),
                )
                .child(icon(
                    IconName::Compare,
                    12.,
                    if comparing { fg } else { t.text3 },
                ))
                .when(
                    self.diff_width >= 420.
                        && (comparing || !tree.visible() || self.diff_width >= 680.),
                    |el| {
                        el.child(
                            div()
                                .max_w(px(108.))
                                .child(truncated(self.compare_label(snapshot, from.as_deref()))),
                        )
                    },
                )
                .child(icon(IconName::ChevronDown, 10., fg));
            chip = if comparing {
                chip.bg(t.accent_dim)
            } else {
                if self.header.tray == Tray::Compare {
                    chip = chip.bg(t.bg_hover);
                }
                chip.hover(|style| style.bg(t.bg_hover).text_color(t.text1))
            };
            chip
        });
        if comparing {
            compare = compare.child(
                div()
                    .id("compare-reset")
                    .role(Role::Button)
                    .aria_label("Back to the parent diff")
                    .tabbable(cx)
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(px(18.))
                    .h(px(22.))
                    .rounded_r(px(RADIUS_S))
                    .bg(t.accent_dim)
                    .cursor_pointer()
                    .hover(|style| style.bg(Theme::fade(t.accent, 0.3)))
                    .tooltip(tooltip("Back to the parent diff"))
                    .on_click(
                        cx.listener(|this, _, _, cx| this.set_compare(CompareMode::Parent, cx)),
                    )
                    .child(icon(IconName::Close, 10., t.accent_strong)),
            );
        }
        h_flex()
            .flex_shrink_0()
            .gap(px(4.))
            .min_h(px(24.))
            .child(compare)
            .when(!tree.visible(), |el| {
                el.children(self.render_files_menu(None, window, cx))
            })
            .when(self.stack_controls(tree), |el| el.child(div().flex_1()))
            .child(self.diff_toggles(tree, cx))
            .child(self.layout_toggle(cx))
    }

    fn select_file_row(&mut self, index: usize, cx: &mut Context<Self>) {
        let last = self.surface.read(cx).files().len().saturating_sub(1);
        self.header.files_cursor = index.min(last);
        self.header
            .files_scroll
            .scroll_to_item(self.header.files_cursor, gpui::ScrollStrategy::Nearest);
        cx.notify();
    }

    /// "N files +a −r": the jump-to-a-file menu.
    pub(in crate::views::workbench) fn render_files_menu(
        &mut self,
        tree_room: Option<f32>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let t = theme(cx);
        let files = self.surface.read(cx).files();
        self.diff.current()?;
        let count = files.len();
        if count < 2 {
            return None;
        }
        let state = self.diff.totals_status();
        let (added, removed) = self.diff.totals.known;
        let subtotal = state == Some("Partial") && (added > 0 || removed > 0);
        let label = counted(count, "file");
        let description = match state {
            Some("Partial") if subtotal => format!(
                "{label}, at least {added} added and {removed} removed. Some files could not be counted."
            ),
            Some("Partial") => format!("{label}, line totals unavailable for some files"),
            Some(status) => format!("{label}, {status}"),
            None => format!("{label}, {added} added, {removed} removed"),
        };
        let open = self.header.files.is_open();
        let stat = |sign: &str, n: u64, color: Hsla| {
            (n > 0).then(|| {
                div()
                    .font_family(t.mono.clone())
                    .text_color(color)
                    .child(format!("{sign}{n}"))
            })
        };
        // The jump menu has one home at a time. In the tree it doubles
        // as the heading and shares its width with the fold button.
        let room = if let Some(room) = tree_room {
            room
        } else if self.diff_width < 680. {
            // A range has no Compare control beside the menu.
            self.diff_width
                - if !self.header.range.is_empty() {
                    180.
                } else if self.diff_width < 420. {
                    248.
                } else {
                    355.
                }
        } else if self.diff_width >= 1000. {
            160.
        } else {
            134.
        };
        let stats_width = 88. + (added.to_string().len() + removed.to_string().len()) as f32 * 7.;
        let mut button = h_flex()
            .id("files-button")
            .debug_selector(|| "files-button".into())
            .role(Role::Button)
            .aria_label(format!("Jump to a file: {description}"))
            .aria_expanded(open)
            .gap(px(6.))
            .h(px(24.))
            .px(px(7.))
            .rounded(px(RADIUS_S))
            .text_color(t.text2)
            .tabular()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(t.text1)
                    .child(counted(count, "file")),
            )
            .child(icon(IconName::ChevronDown, 11., t.text3))
            .when_some(state.filter(|_| room >= 145.), |el, status| {
                el.child(div().text_color(t.text3).child(status))
            })
            .when(
                (state.is_none() && room >= stats_width)
                    || (subtotal && room >= (stats_width + 48.).max(145.)),
                |el| {
                    el.children(stat("+", added, t.add_fg))
                        .children(stat("−", removed, t.del_fg))
                },
            )
            .when(
                state.is_none()
                    && (added > 0 || removed > 0)
                    && added + removed <= u64::from(u32::MAX)
                    && room >= stats_width + 50.,
                |el| el.child(diffstat(added as u32, removed as u32, cx)),
            );
        button = button
            .when(open, |el| el.bg(t.bg_hover))
            .tabbable(cx)
            .cursor_pointer()
            .hover(|style| style.bg(t.bg_hover).text_color(t.text1))
            .tooltip(tooltip(format!("Jump to a file · {description}")))
            .on_click(cx.listener(|this, _, window, cx| {
                this.header.files.toggle(window, cx);
                this.select_file_row(this.diff.active_file, cx);
                cx.notify();
            }));
        let mut anchor = div().relative().child(button);
        if open {
            let list = vertical_only(gpui::uniform_list(
                "files-list",
                count,
                cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                    let t = theme(cx);
                    let stat = |sign: &str, n: u32, color: Hsla| {
                        (n > 0).then(|| div().text_color(color).child(format!("{sign}{n}")))
                    };
                    let files = this.surface.read(cx).files();
                    range
                        .filter_map(|index| {
                            let file = files.get(index)?;
                            let selected = index == this.header.files_cursor;
                            let (glyph, hue) = status_glyph(file.status, &t);
                            let (dir, name) = split_path(&file.path);
                            let (added, removed) = file.counts().unwrap_or_default();
                            let row = h_flex()
                                .id(("jump-file", index))
                                .debug_selector(move || format!("jump-file-{index}"))
                                .role(Role::ListBoxOption)
                                .aria_selected(selected)
                                .when(selected, |row| row.aria_active_descendant().bg(t.bg_hover))
                                .aria_label(file_title(&file.path, file.renamed_from.as_deref()))
                                .w_full()
                                .h(px(28.))
                                .gap(px(8.))
                                .px(px(8.))
                                .rounded(px(RADIUS_S))
                                .font_family(t.mono.clone())
                                .text_size(px(TEXT_S))
                                .cursor_pointer()
                                .hover(|style| style.bg(t.bg_hover))
                                // The directory gives way first; the whole path, and
                                // where a rename came from, are on hover.
                                .tooltip(tooltip(file_title(
                                    &file.path,
                                    file.renamed_from.as_deref(),
                                )))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.header.files.close(window, cx);
                                    this.jump_to_file(index, cx);
                                    cx.notify();
                                }))
                                .child(file_icon(name, 14., cx))
                                .child(
                                    h_flex()
                                        .flex_1()
                                        .min_w_0()
                                        .child(
                                            div()
                                                .min_w_0()
                                                .text_color(t.text3)
                                                .child(truncated(dir.to_owned())),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .max_w(px(210.))
                                                .text_color(t.text1)
                                                .child(file_name(name)),
                                        ),
                                )
                                .when(
                                    file.status != jiji_core::snapshot::FileStatus::Modified,
                                    |el| {
                                        el.child(
                                            div()
                                                .text_size(px(TEXT_XS))
                                                .text_color(hue)
                                                .child(glyph),
                                        )
                                    },
                                )
                                .child(
                                    h_flex()
                                        .flex_shrink_0()
                                        .gap(px(6.))
                                        .text_size(px(TEXT_XS))
                                        .children(stat("+", added, t.add_fg))
                                        .children(stat("−", removed, t.del_fg)),
                                );
                            Some(row.into_any_element())
                        })
                        .collect::<Vec<_>>()
                }),
            ))
            .size_full()
            .track_scroll(&self.header.files_scroll);
            let panel = popover(cx)
                .relative()
                .w(px(420.))
                .p(px(4.))
                .child(
                    div()
                        .id("files-menu")
                        .debug_selector(|| "files-menu".into())
                        .h(px((count.min(12) * 28) as f32))
                        .w_full()
                        .child(list),
                )
                .child(scrollbar(
                    "files-menu-scrollbar",
                    &self.header.files_scroll.0.borrow().base_handle,
                ));
            anchor = anchor.child(popover_layer(
                if tree_room.is_some() {
                    Anchor::TopLeft
                } else {
                    Anchor::TopRight
                },
                26.,
                self.header
                    .files
                    .panel("files-panel", Role::ListBox, "Jump to a file", panel)
                    .key_context("FileTree")
                    .on_action(cx.listener(|this, _: &TreeHome, _, cx| this.select_file_row(0, cx)))
                    .on_action(
                        cx.listener(|this, _: &TreeEnd, _, cx| {
                            this.select_file_row(usize::MAX, cx)
                        }),
                    )
                    .on_action(cx.listener(|this, _: &TreeUp, _, cx| {
                        this.select_file_row(this.header.files_cursor.saturating_sub(1), cx)
                    }))
                    .on_action(cx.listener(|this, _: &TreeDown, _, cx| {
                        this.select_file_row(this.header.files_cursor + 1, cx)
                    }))
                    .on_action(cx.listener(|this, _: &TreeActivate, window, cx| {
                        this.header.files.close(window, cx);
                        this.jump_to_file(this.header.files_cursor, cx);
                        cx.notify();
                    })),
                cx.listener(|this, _, window, cx| {
                    this.header.files.close(window, cx);
                    cx.notify();
                }),
            ));
        }
        Some(anchor.into_any_element())
    }
}
