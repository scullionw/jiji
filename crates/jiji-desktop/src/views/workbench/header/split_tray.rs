//! The split tray: carve a change in two by file, hunk or line, or move
//! the picked part into another change.

use gpui::{div, prelude::*, px, AnyElement, Context, Window};
use jiji_core::snapshot::{DiffLineKind, FileDiff, GraphNode, RepoSnapshot};

use super::{title_or_none, SplitDestination};
use crate::logic::inspect::{
    bookmarks_at, descendants_of, find_node, move_direction, MoveDirection,
};
use crate::logic::split::{can_select_hunks, file_hunks, movable, split_summary, splittable};
use crate::logic::text::{counted, short_id};
use crate::theme::{theme, RADIUS_M, TEXT_S};
use crate::ui::input::grip;
use crate::ui::{btn, h_flex, segmented, ScrollY as _, Segment};
use crate::views::workbench::WorkbenchView;

/// Metro is editable. Only point to the sample fix while it is still
/// present and can be picked separately from the timetable change.
fn metro_hint(files: &[FileDiff]) -> Option<String> {
    let schedule = files.iter().find(|file| file.path == "schedule.js")?;
    let hunks = file_hunks(schedule);
    if hunks.len() < 2 || !can_select_hunks(schedule) {
        return None;
    }
    let index = hunks.iter().position(|hunk| {
        hunk.lines.iter().any(|line| {
            line.kind == DiffLineKind::Added
                && line.segments.iter().any(|s| s.text.contains("padStart"))
        })
    })?;
    Some(format!(
        "Check Hunk {} in schedule.js to split out the time fix",
        index + 1
    ))
}

impl WorkbenchView {
    pub(super) fn render_split_tray(
        &mut self,
        snapshot: &RepoSnapshot,
        node: &GraphNode,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let t = theme(cx);
        let acting = self.header.acting;
        let dest = self.header.split_dest;
        let into = dest == SplitDestination::Existing;
        let sibling = dest == SplitDestination::Sibling;
        let wc = node.id == snapshot.working_copy;
        let title = self.tray_title(
            &format!("Split **{}**", short_id(&node.id, 4)),
            format!("\u{201c}{}\u{201d}", title_or_none(&node.description)),
            cx,
        );
        let quiet = |text: &'static str| {
            div()
                .mt(px(8.))
                .text_size(px(TEXT_S))
                .text_color(t.text3)
                .child(text)
        };
        let Some(diff) = self.split_diff().cloned() else {
            let cancel = self.cancel_button("Cancel", cx);
            return self
                .tray(false, "Split this change", cx)
                .child(title)
                .child(quiet("Loading the file list…"))
                .child(self.confirm_row(String::new(), vec![cancel], cx))
                .into_any_element();
        };
        let files = diff.files.as_slice();
        if !movable(files) {
            let cancel = self.cancel_button("Cancel", cx);
            return self
                .tray(false, "Split this change", cx)
                .child(title)
                .child(quiet(
                    "This change touches no files — there is nothing to split or move.",
                ))
                .child(self.confirm_row(String::new(), vec![cancel], cx))
                .into_any_element();
        }
        let summary = split_summary(&diff, &self.header.split);
        let ready = self.split_ready(&summary, cx);
        let marks = bookmarks_at(snapshot, &node.id);
        let names = marks
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let descendants = descendants_of(snapshot, &node.id);
        let counts = [
            (summary.whole, "file"),
            (summary.hunks, "hunk"),
            (summary.lines, "line"),
        ]
        .into_iter()
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| counted(n, unit))
        .collect::<Vec<_>>()
        .join(", ");

        let this = cx.entity().downgrade();
        let mut controls = h_flex().mt(px(8.)).gap(px(8.)).flex_wrap().child(
            segmented(
                "split-mode",
                "Where the checked selection goes",
                vec![
                    Segment::text(SplitDestination::Stack, "Stack"),
                    Segment::text(SplitDestination::Sibling, "Siblings"),
                    Segment::text(SplitDestination::Existing, "Move to…"),
                ],
                &dest,
                cx,
                move |dest, window, cx| {
                    let dest = *dest;
                    let _ = this.update(cx, |this, cx| {
                        this.header.split_dest = dest;
                        this.header.error = None;
                        this.header.dest = None;
                        if dest == SplitDestination::Existing {
                            this.focus_filter_or_list(window, cx);
                        }
                        cx.notify();
                    });
                },
            )
            .debug_selector(|| "split-mode".into()),
        );
        if !counts.is_empty() {
            controls = controls.child(
                div()
                    .id("drag-checked")
                    .debug_selector(|| "drag-checked".into())
                    .text_size(px(TEXT_S))
                    .text_color(t.accent_strong)
                    .cursor(gpui::CursorStyle::OpenHand)
                    .tooltip(crate::ui::tooltip(
                        "Drag checked edits to a change in the graph",
                    ))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|this, e: &gpui::MouseDownEvent, _, _| {
                            this.press_edits(None, e.position)
                        }),
                    )
                    .child("⠿ Checked edits"),
            );
        }
        if into {
            controls = controls.children(self.dest_filter(window, cx));
        }
        let mut tray = self.tray(
            false,
            if into {
                "Move changes"
            } else {
                "Split this change"
            },
            cx,
        );
        let mut details = crate::ui::v_flex()
            .id("split-plan")
            .max_h(px(
                (f32::from(window.viewport_size().height) * 0.46 - 54.).max(134.)
            ))
            .scroll_y()
            .child(controls);
        let mut effects = Vec::new();
        if !into && !diff.truncated && !splittable(files) {
            details = details.child(quiet(
                "This file can only move as a whole. Choose an existing change.",
            ));
        } else if !into {
            let focused = self.header.split_desc.read(cx).is_focused(window);
            details = details
                .child(self.label("Description for the checked items", cx))
                .child(
                    div()
                        .relative()
                        .flex()
                        .px(px(8.))
                        .py(px(6.))
                        .rounded(px(RADIUS_M))
                        .border_1()
                        .border_color(if focused { t.accent } else { t.border1 })
                        .bg(t.bg1)
                        .font_family(t.mono.clone())
                        .text_size(px(TEXT_S))
                        .line_height(px(18.))
                        .debug_selector(|| "split-description-field".into())
                        .child(self.header.split_desc.clone())
                        .child(grip(
                            &self.header.split_desc,
                            "Resize description",
                            window,
                            cx,
                        )),
                );
            let where_to = if sibling {
                "a sibling on the same parents"
            } else {
                "a child on top"
            };
            let mut effect = format!(
                "Checked items keep **{}**. Unchecked items move to {where_to} with the original description.",
                short_id(&node.id, 4)
            );
            if wc {
                effect.push_str(if sibling {
                    " Only the unchecked edits stay in your working copy."
                } else {
                    " Working files stay unchanged."
                });
            }
            if !names.is_empty() {
                effect.push_str(&format!(" Bookmarks ({names}) follow the unchecked edits."));
            }
            if sibling {
                effect.push_str(" Any children inherit both changes.");
            } else if !descendants.is_empty() {
                effect.push_str(&format!(
                    " Rebase {}.",
                    counted(descendants.len(), "descendant")
                ));
            }
            effects.push((effect, false));
        } else {
            details = details
                .child(self.label("Move checked items into", cx))
                .child(self.dest_list(
                    "Move destination",
                    "No matching destination",
                    96.,
                    window,
                    cx,
                ));
            if let Some(dest) = self
                .current_dest(cx)
                .as_deref()
                .and_then(|id| find_node(snapshot, id))
            {
                let direction = move_direction(snapshot, &node.id, &dest.id);
                let mut effect = format!("Move to **{}**. ", short_id(&dest.id, 4));
                if summary.all_covered {
                    effect.push_str(&format!("This abandons **{}**. ", short_id(&node.id, 4)));
                    if !names.is_empty() {
                        effect.push_str(&format!("Bookmarks ({names}) move to its parent. "));
                    }
                }
                if node.id == snapshot.working_copy && summary.all_covered {
                    effect.push_str("The working copy starts fresh on its parent. ");
                } else if dest.id == snapshot.working_copy
                    || (node.id == snapshot.working_copy
                        && direction != Some(MoveDirection::Backwards))
                {
                    effect.push_str("Working copy files will change. ");
                }
                effect.push_str("Overlapping edits may conflict.");
                effects.push((effect, summary.all_covered));
            }
        }
        if diff.truncated {
            effects.push(("Unlisted files stay unchecked.".to_owned(), true));
        }
        if !effects.is_empty() {
            details = details.child(self.consequences(effects, cx));
        }
        tray = tray.child(details);
        let example = counts.is_empty()
            && wc
            && dest == SplitDestination::Stack
            && self.app.read(cx).is_demo(&snapshot.repo_path);
        let hint = if let Some(hint) = example.then(|| metro_hint(files)).flatten() {
            hint
        } else if counts.is_empty() {
            "Check files, hunks or lines in the diff".to_owned()
        } else if ready {
            format!("{counts} · ⌘↵ to confirm")
        } else if into {
            "Choose a destination".to_owned()
        } else {
            "Leave something unchecked for the other change".to_owned()
        };
        let buttons = vec![
            self.cancel_button("Cancel", cx),
            btn(
                "confirm-go",
                match (acting, into) {
                    (true, true) => "Moving…",
                    (true, false) => "Splitting…",
                    (false, true) if summary.all_covered => "Squash here",
                    (false, true) => "Move here",
                    (false, false) if sibling => "Split into siblings",
                    (false, false) if wc => "Commit selected",
                    (false, false) => "Split",
                },
            )
            .primary()
            .disabled(acting || !ready)
            .on_click(cx.listener(|this, _, window, cx| this.submit_split(window, cx)))
            .into_any_element(),
        ];
        tray.child(self.confirm_row(hint, buttons, cx))
            .into_any_element()
    }
}
