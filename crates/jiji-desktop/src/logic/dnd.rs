//! Drag-and-drop policy for the graph: what dropping one change onto
//! another means, decided in one place before anything runs. The rows, the
//! floating plan card, the status bar and the drop itself all render this
//! shared plan instead of inventing their own rules. Dropping onto a row
//! makes that row the new parent — `jj rebase -s` by default, `jj rebase
//! -r` when the change moves alone — and the preview is the plan step:
//! releasing confirms the rebase. Shift opens a squash for review instead.

use jiji_core::snapshot::{GraphNode, NodeKind, RepoSnapshot};

use super::inspect::{descendants_of, find_node, is_ancestor};
use crate::logic::text::{counted, short_id};

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DropOp {
    #[default]
    Rebase,
    Move,
    Squash,
    Bookmark,
    Edit,
    Range,
}

/// What releasing the pointer here would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropPlan {
    Allowed {
        op: DropOp,
        /// The gesture had to degrade to a lone move because the target
        /// sits inside the dragged stack — the card says so before the
        /// drop.
        forced_alone: bool,
        summary: String,
        consequences: Vec<String>,
    },
    Refused(String),
}

impl DropPlan {
    pub fn allowed(&self) -> bool {
        matches!(self, DropPlan::Allowed { .. })
    }
}

/// Immutable rows stay put — same rule as the change header's verbs.
/// Divergent copies drag fine: their node ids are commit-keyed, which is
/// exactly how a mutation picks one side deliberately.
pub fn can_drag(node: &GraphNode) -> bool {
    node.kind != NodeKind::Immutable
}

/// The changes a drop would rewrite: the source, plus its descendants when
/// they come along. The graph washes this set while a row is in hand.
pub fn drag_affected_ids(snapshot: &RepoSnapshot, source: &str, moves_alone: bool) -> Vec<String> {
    let mut ids = vec![source.to_owned()];
    if !moves_alone {
        ids.extend(
            descendants_of(snapshot, source)
                .into_iter()
                .map(|n| n.id.clone()),
        );
    }
    ids
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub enum Payload {
    #[default]
    Change,
    Bookmark(String),
    WorkingCopy,
    Range(Vec<String>),
    File(String),
    Checked,
}

impl Payload {
    pub fn plan(
        &self,
        snapshot: &RepoSnapshot,
        source: &str,
        target: &str,
        gesture: DropOp,
    ) -> DropPlan {
        let Some(dest) = find_node(snapshot, target) else {
            return DropPlan::Refused("That change left the graph".into());
        };
        let short = short_id(target, 6);
        let (op, summary, note) = match self {
            Self::Change => return plan_drop(snapshot, source, target, gesture),
            Self::Bookmark(name) => {
                let Some(bookmark) = snapshot
                    .bookmarks
                    .iter()
                    .find(|b| b.is_local && &b.name == name)
                else {
                    return DropPlan::Refused("That local bookmark is gone".into());
                };
                let conflict = snapshot
                    .conflicts
                    .iter()
                    .find(|c| c.bookmark_name() == Some(name.as_str()));
                if bookmark.target != source
                    && !conflict.is_some_and(|c| c.targets.iter().any(|id| id == source))
                {
                    return DropPlan::Refused("The bookmark moved".into());
                }
                if source == target && conflict.is_none() {
                    return DropPlan::Refused(format!("{name} already points here"));
                }
                let direction = if is_ancestor(snapshot, source, target) {
                    ""
                } else if is_ancestor(snapshot, target, source) {
                    " backwards"
                } else {
                    " sideways"
                };
                let summary = if conflict.is_some() {
                    format!("Resolve {name} at {short}")
                } else {
                    format!("Move {name}{direction} to {short}")
                };
                (
                    DropOp::Bookmark,
                    summary,
                    "Only the local bookmark moves. No push.",
                )
            }
            Self::WorkingCopy => {
                if snapshot.working_copy != source {
                    return DropPlan::Refused("The working copy moved".into());
                }
                if dest.kind != NodeKind::Mutable {
                    return DropPlan::Refused(
                        if target == source {
                            "Already editing this change"
                        } else {
                            "Cannot edit an immutable change"
                        }
                        .into(),
                    );
                }
                (
                    DropOp::Edit,
                    format!("Edit {short}"),
                    "Check out its files. Your previous edits stay in their change.",
                )
            }
            Self::Range(ids) => {
                if ids.iter().any(|id| id == target) {
                    return DropPlan::Refused("Choose a parent outside the selection".into());
                }
                if !super::inspect::valid_range(snapshot, ids)
                    || !ids
                        .iter()
                        .all(|id| find_node(snapshot, id).is_some_and(can_drag))
                    || !ids.windows(2).all(|pair| {
                        find_node(snapshot, &pair[0]).is_some_and(|n| {
                            n.parent_count == 1 && n.parents.first() == Some(&pair[1])
                        })
                    })
                {
                    return DropPlan::Refused("Select a linear stack of mutable changes".into());
                }
                (
                    DropOp::Range,
                    format!("Rebase {} onto {short}", counted(ids.len(), "change")),
                    "Review the selected changes before rebasing.",
                )
            }
            Self::File(_) | Self::Checked => {
                let plan = plan_drop(snapshot, source, target, DropOp::Squash);
                if !plan.allowed() {
                    return plan;
                }
                (
                    DropOp::Squash,
                    format!("Move edits into {short}"),
                    "Review the selection and confirm in the diff.",
                )
            }
        };
        DropPlan::Allowed {
            op,
            forced_alone: false,
            summary,
            consequences: vec![note.to_owned()],
        }
    }
}

pub fn plan_drop(
    snapshot: &RepoSnapshot,
    source_id: &str,
    target_id: &str,
    gesture: DropOp,
) -> DropPlan {
    let Some(source) = find_node(snapshot, source_id).filter(|node| can_drag(node)) else {
        return DropPlan::Refused("Immutable changes cannot be rebased".into());
    };
    let Some(target) = find_node(snapshot, target_id) else {
        // A refresh can land mid-drag and take the row with it.
        return DropPlan::Refused("That change left the snapshot".into());
    };
    if target.id == source.id {
        return DropPlan::Refused("A change cannot become its own parent".into());
    }

    if gesture == DropOp::Squash {
        if !can_drag(target) {
            return DropPlan::Refused("Cannot squash into an immutable change".into());
        }
        if source.is_empty {
            return DropPlan::Refused("This change has no files to move".into());
        }
        return DropPlan::Allowed {
            op: gesture,
            forced_alone: false,
            summary: format!("Squash into {}", short_id(target_id, 4)),
            consequences: vec!["Review the files and confirm in the diff.".into()],
        };
    }
    let alone = gesture == DropOp::Move;
    let descendants = descendants_of(snapshot, source_id);
    let target_in_stack = is_ancestor(snapshot, source_id, target_id);
    let filtered = snapshot.may_hide_descendants();
    // Dropping below its own descendants has exactly one legal meaning —
    // the lone move that reorders the stack — so the gesture degrades to
    // it and the plan says so instead of refusing.
    let forced_alone = target_in_stack && !alone;
    let op = if target_in_stack || alone {
        DropOp::Move
    } else {
        DropOp::Rebase
    };

    let sole_parent = source.parent_count == 1 && source.parents.first() == Some(&target.id);
    if sole_parent && (op == DropOp::Rebase || (!filtered && descendants.is_empty())) {
        return DropPlan::Refused(format!(
            "Already the parent of {} — nothing would move",
            short_id(&source.id, 4)
        ));
    }

    let dest = short_id(&target.id, 4);
    let parents_label = source
        .parents
        .iter()
        .map(|id| short_id(id, 4))
        .collect::<Vec<_>>()
        .join(", ");
    let is_child_target = target.parents.contains(&source.id);

    let summary = if op == DropOp::Rebase {
        if filtered {
            format!("Rebase onto {dest} — including hidden descendants")
        } else if descendants.is_empty() {
            format!("Rebase onto {dest}")
        } else {
            format!(
                "Rebase onto {dest} — with {}",
                counted(descendants.len(), "descendant")
            )
        }
    } else if sole_parent {
        format!(
            "Extract {} — its descendants skip past it",
            short_id(&source.id, 4)
        )
    } else if is_child_target {
        format!("Move onto {dest} — swapping their order")
    } else if target_in_stack {
        format!("Move onto {dest} — reordering the stack")
    } else {
        format!("Move onto {dest} — only this change")
    };

    let mut consequences = Vec::new();
    if forced_alone {
        consequences.push(format!(
            "{dest} is inside the dragged stack, so this change moves alone."
        ));
    }
    if op == DropOp::Move && filtered {
        consequences.push("Any descendants, including hidden ones, stay behind.".into());
    } else if op == DropOp::Move && !descendants.is_empty() {
        consequences.push(if sole_parent {
            format!(
                "It stays on {parents_label}; {} reparent onto {parents_label}.",
                counted(descendants.len(), "descendant")
            )
        } else {
            format!(
                "{} stay{} behind, reparented onto {parents_label}.",
                counted(descendants.len(), "descendant"),
                if descendants.len() == 1 { "s" } else { "" }
            )
        });
    }
    if source.parent_count > 1 {
        consequences.push(format!(
            "Its {} parents are replaced by the destination — the merge is dissolved.",
            source.parent_count
        ));
    }
    let working_copy = &snapshot.working_copy;
    if source.id == *working_copy {
        consequences.push("The working copy moves with it.".into());
    } else if descendants.iter().any(|d| d.id == *working_copy) {
        consequences.push(
            if op == DropOp::Rebase {
                "The working copy follows the rebase."
            } else {
                "The working copy stays behind."
            }
            .into(),
        );
    }

    DropPlan::Allowed {
        op,
        forced_alone,
        summary,
        consequences,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::snapshot;

    /// A mutable change with a mutable child: (parent, child).
    fn stacked_pair(snapshot: &RepoSnapshot) -> (&GraphNode, &GraphNode) {
        snapshot
            .nodes
            .iter()
            .filter(|node| node.kind != NodeKind::Immutable && node.parents.len() == 1)
            .find_map(|child| {
                let parent = find_node(snapshot, &child.parents[0])?;
                (parent.kind != NodeKind::Immutable).then_some((parent, child))
            })
            .expect("the mock snapshot has a mutable stack")
    }

    #[test]
    fn immutable_rows_stay_put_and_nothing_parents_itself() {
        let snapshot = snapshot();
        let immutable = snapshot
            .nodes
            .iter()
            .find(|node| node.kind == NodeKind::Immutable)
            .unwrap();
        let (parent, child) = stacked_pair(&snapshot);
        assert!(!can_drag(immutable) && can_drag(child));
        assert!(!plan_drop(&snapshot, &immutable.id, &child.id, DropOp::Rebase).allowed());
        assert_eq!(
            plan_drop(&snapshot, &child.id, &child.id, DropOp::Rebase),
            DropPlan::Refused("A change cannot become its own parent".into())
        );
        // Onto the parent it already has: nothing would move.
        assert!(matches!(
            plan_drop(&snapshot, &child.id, &parent.id, DropOp::Rebase),
            DropPlan::Refused(reason) if reason.starts_with("Already the parent")
        ));
        assert!(!plan_drop(&snapshot, &child.id, "gone", DropOp::Rebase).allowed());
    }

    #[test]
    fn dropping_into_its_own_stack_degrades_to_a_lone_move() {
        let snapshot = snapshot();
        let (parent, child) = stacked_pair(&snapshot);
        let plan = plan_drop(&snapshot, &parent.id, &child.id, DropOp::Rebase);
        let DropPlan::Allowed {
            op,
            forced_alone,
            summary,
            consequences,
        } = plan
        else {
            panic!("a reorder is allowed");
        };
        assert_eq!(op, DropOp::Move);
        assert!(forced_alone);
        assert!(summary.contains("swapping their order"), "{summary}");
        assert!(consequences[0].contains("moves alone"));
    }

    #[test]
    fn a_rebase_takes_descendants_and_alt_leaves_them() {
        let snapshot = snapshot();
        let (parent, _) = stacked_pair(&snapshot);
        let elsewhere = snapshot
            .nodes
            .iter()
            .find(|node| {
                node.id != parent.id
                    && !parent.parents.contains(&node.id)
                    && !descendants_of(&snapshot, &parent.id)
                        .iter()
                        .any(|d| d.id == node.id)
            })
            .unwrap();
        let descendants = descendants_of(&snapshot, &parent.id).len();
        let with = plan_drop(&snapshot, &parent.id, &elsewhere.id, DropOp::Rebase);
        assert!(matches!(
            &with,
            DropPlan::Allowed { op: DropOp::Rebase, summary, .. }
                if summary.contains(&format!("with {descendants} descendant"))
        ));
        let alone = plan_drop(&snapshot, &parent.id, &elsewhere.id, DropOp::Move);
        assert!(matches!(
            &alone,
            DropPlan::Allowed { op: DropOp::Move, forced_alone: false, summary, .. }
                if summary.ends_with("only this change")
        ));
        assert_eq!(
            drag_affected_ids(&snapshot, &parent.id, true),
            std::slice::from_ref(&parent.id)
        );
        assert_eq!(
            drag_affected_ids(&snapshot, &parent.id, false).len(),
            descendants + 1
        );
    }

    #[test]
    fn dragging_a_conflicted_bookmark_can_choose_either_original_target() {
        let mut repo = crate::testing::snapshot();
        let mark = repo.bookmarks.iter().find(|b| b.is_local).unwrap().clone();
        let id = &mark.target;
        let other = repo.nodes.iter().find(|n| n.id != *id).unwrap().id.clone();
        let payload = Payload::Bookmark(mark.name.clone());
        assert!(!payload.plan(&repo, id, id, DropOp::Move).allowed());
        assert!(!payload.plan(&repo, &other, id, DropOp::Rebase).allowed());
        repo.conflicts
            .push(jiji_core::snapshot::ConflictItem::bookmark(
                &mark.name,
                vec![id.clone(), other.clone()],
            ));
        assert!(payload.plan(&repo, id, id, DropOp::Move).allowed());
        assert!(payload.plan(&repo, &other, &other, DropOp::Move).allowed());
        assert!(matches!(
            payload.plan(&repo, id, &other, DropOp::Squash),
            DropPlan::Allowed {
                op: DropOp::Bookmark,
                ..
            }
        ));
    }

    // ── Ported from the Tauri app's dnd.test.ts ──

    fn node(id: &str, kind: NodeKind, parents: &[&str]) -> GraphNode {
        GraphNode {
            id: id.into(),
            change_id: id.into(),
            commit_id: format!("c-{id}"),
            description: format!("change {id}"),
            author: "test".into(),
            timestamp: "2026-06-10T12:00:00Z".into(),
            kind,
            parents: parents.iter().map(|p| (*p).to_owned()).collect(),
            elided_parents: vec![],
            bookmarks: vec![],
            tags: vec![],
            is_empty: false,
            has_conflict: false,
            is_divergent: false,
            held: false,
            old_copies_held: false,
            remote_bookmarks: vec![],
            parent_count: parents.len() as u32,
        }
    }

    fn graph(nodes: Vec<GraphNode>, working_copy: &str) -> RepoSnapshot {
        RepoSnapshot {
            nodes,
            working_copy: working_copy.into(),
            workstreams: vec![],
            bookmarks: vec![],
            ..snapshot()
        }
    }

    /// top → mid → low → base, beside a sibling on the same base.
    fn stacked() -> RepoSnapshot {
        graph(
            vec![
                node("top", NodeKind::WorkingCopy, &["mid"]),
                node("mid", NodeKind::Mutable, &["low"]),
                node("low", NodeKind::Mutable, &["base"]),
                node("side", NodeKind::Mutable, &["base"]),
                node("base", NodeKind::Immutable, &[]),
            ],
            "top",
        )
    }

    /// The plan's (op, forced alone, summary, consequences); panics on a
    /// refusal.
    fn allowed(plan: DropPlan) -> (DropOp, bool, String, Vec<String>) {
        match plan {
            DropPlan::Allowed {
                op,
                forced_alone,
                summary,
                consequences,
            } => (op, forced_alone, summary, consequences),
            DropPlan::Refused(reason) => panic!("refused: {reason}"),
        }
    }

    fn refused(reason: &str) -> DropPlan {
        DropPlan::Refused(reason.into())
    }

    #[test]
    fn mutable_and_working_copy_rows_drag_and_immutable_ones_do_not() {
        assert!(can_drag(&node("a", NodeKind::Mutable, &[])));
        assert!(can_drag(&node("a", NodeKind::WorkingCopy, &[])));
        assert!(!can_drag(&node("a", NodeKind::Immutable, &[])));
    }

    #[test]
    fn squash_can_target_the_current_parent_but_never_trunk_or_itself() {
        let snapshot = stacked();
        let drop = |id| plan_drop(&snapshot, "mid", id, DropOp::Squash);
        assert_eq!(allowed(drop("low")).0, DropOp::Squash);
        assert_eq!(allowed(drop("side")).0, DropOp::Squash);
        assert!(!drop("base").allowed());
        assert!(!drop("mid").allowed());
    }

    #[test]
    fn a_drop_rebases_with_descendants_onto_any_change_trunk_included() {
        let snapshot = stacked();
        let (op, forced, summary, _) = allowed(plan_drop(&snapshot, "low", "side", DropOp::Rebase));
        assert_eq!((op, forced), (DropOp::Rebase, false));
        assert_eq!(summary, "Rebase onto side — with 2 descendants");
        // Onto trunk is the everyday gesture; immutable is fine.
        let (op, ..) = allowed(plan_drop(&snapshot, "mid", "base", DropOp::Rebase));
        assert_eq!(op, DropOp::Rebase);
    }

    #[test]
    fn with_option_held_the_change_moves_alone() {
        let snapshot = stacked();
        let (op, forced, summary, consequences) =
            allowed(plan_drop(&snapshot, "low", "side", DropOp::Move));
        assert_eq!((op, forced), (DropOp::Move, false));
        assert_eq!(summary, "Move onto side — only this change");
        assert!(consequences.contains(&"2 descendants stay behind, reparented onto base.".into()));
        assert!(consequences.contains(&"The working copy stays behind.".into()));
    }

    #[test]
    fn option_never_takes_children_hidden_by_a_revset_or_row_limit() {
        let mut snapshot = stacked();
        snapshot.nodes.retain(|n| n.id != "mid" && n.id != "top");
        for view in [jiji_core::snapshot::SnapshotView::Mine, snapshot.view.clone()] {
            snapshot.view = view;
            snapshot.truncated = snapshot.view.includes_all_workstreams();
            assert_eq!(
                allowed(plan_drop(&snapshot, "low", "side", DropOp::Move)).0,
                DropOp::Move
            );
            assert_eq!(
                allowed(plan_drop(&snapshot, "low", "base", DropOp::Move)).0,
                DropOp::Move
            );
            let (op, _, text, _) = allowed(plan_drop(&snapshot, "low", "side", DropOp::Rebase));
            assert_eq!(op, DropOp::Rebase);
            assert!(text.contains("hidden"));
        }
    }

    #[test]
    fn a_target_inside_the_dragged_stack_makes_it_a_lone_move() {
        let snapshot = stacked();
        let (op, forced, summary, consequences) =
            allowed(plan_drop(&snapshot, "low", "mid", DropOp::Rebase));
        assert_eq!((op, forced), (DropOp::Move, true));
        assert_eq!(summary, "Move onto mid — swapping their order");
        assert_eq!(
            consequences[0],
            "mid is inside the dragged stack, so this change moves alone."
        );
        // Further up the stack it reorders rather than swaps.
        let (_, forced, summary, _) = allowed(plan_drop(&snapshot, "low", "top", DropOp::Move));
        assert!(!forced);
        assert_eq!(summary, "Move onto top — reordering the stack");
    }

    #[test]
    fn a_change_never_drops_onto_itself_or_the_parent_it_has() {
        let snapshot = stacked();
        assert_eq!(
            plan_drop(&snapshot, "mid", "mid", DropOp::Rebase),
            refused("A change cannot become its own parent")
        );
        assert_eq!(
            plan_drop(&snapshot, "top", "mid", DropOp::Rebase),
            refused("Already the parent of top — nothing would move")
        );
    }

    #[test]
    fn option_onto_the_parent_extracts_the_change() {
        let (op, _, summary, consequences) =
            allowed(plan_drop(&stacked(), "low", "base", DropOp::Move));
        assert_eq!(op, DropOp::Move);
        assert_eq!(summary, "Extract low — its descendants skip past it");
        assert!(
            consequences.contains(&"It stays on base; 2 descendants reparent onto base.".into())
        );
    }

    #[test]
    fn the_card_names_a_dissolved_merge_and_where_the_working_copy_goes() {
        let mut merged = graph(
            vec![
                node("wc", NodeKind::WorkingCopy, &["mid", "side"]),
                node("mid", NodeKind::Mutable, &["base"]),
                node("side", NodeKind::Mutable, &["base"]),
                node("base", NodeKind::Immutable, &[]),
            ],
            "wc",
        );
        let (op, _, _, consequences) = allowed(plan_drop(&merged, "wc", "base", DropOp::Rebase));
        assert_eq!(op, DropOp::Rebase);
        assert!(consequences.contains(
            &"Its 2 parents are replaced by the destination — the merge is dissolved.".into()
        ));
        assert!(consequences.contains(&"The working copy moves with it.".into()));
        merged.nodes[0].parents.pop();
        let (.., consequences) = allowed(plan_drop(&merged, "wc", "mid", DropOp::Rebase));
        assert!(consequences.iter().any(|s| s.contains("2 parents")));
        let (.., consequences) = allowed(plan_drop(&stacked(), "low", "side", DropOp::Rebase));
        assert!(consequences.contains(&"The working copy follows the rebase.".into()));
    }

    #[test]
    fn immutable_sources_and_vanished_targets_are_refused() {
        let snapshot = stacked();
        assert_eq!(
            plan_drop(&snapshot, "base", "side", DropOp::Rebase),
            refused("Immutable changes cannot be rebased")
        );
        assert_eq!(
            plan_drop(&snapshot, "low", "gone", DropOp::Rebase),
            refused("That change left the snapshot")
        );
    }

    #[test]
    fn a_drag_washes_the_changes_it_would_rewrite() {
        let snapshot = stacked();
        assert_eq!(
            drag_affected_ids(&snapshot, "low", false),
            ["low", "mid", "top"]
        );
        assert_eq!(drag_affected_ids(&snapshot, "low", true), ["low"]);
        assert_eq!(drag_affected_ids(&snapshot, "top", false), ["top"]);
    }
}
