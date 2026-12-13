//! Split the same local first-parent run the classic publish planner sees.
//! Only missing branches are named here. Existing names, including the PR
//! chosen for an ambiguous bookmark, retain their usual precedence.
use super::*;
use std::collections::{BTreeMap, HashMap, HashSet};

pub(super) fn segments<'a>(
    snapshot: &'a RepoSnapshot,
    prs: &RepoPrState,
    parts: crate::stacks::Segments<'a>,
    requested: &BTreeMap<String, String>,
    warnings: &mut Vec<String>,
) -> Result<Vec<PlannedSegment<'a>>, ForgeError> {
    let mut changes = vec![];
    for run in parts.named {
        let size = run.nodes.len();
        for (index, node) in run.nodes.into_iter().enumerate() {
            changes.push((node, (index + 1 == size).then_some(run.bookmark)));
        }
    }
    changes.extend(parts.tail.into_iter().map(|node| (node, None)));
    if parts.parent.is_none_or(|p| !p.is_settled())
        && changes.first().is_some_and(|(n, _)| n.parent_count > 0)
    {
        return Err(ForgeError::Plan(
            "Load the complete stack through its base before publishing each change.".into(),
        ));
    }
    let mut names = Branches::default();
    for name in snapshot
        .bookmarks
        .iter()
        .map(|b| b.name.as_str())
        .chain(prs.by_branch.keys().map(String::as_str))
        .chain(std::iter::once(snapshot.trunk_bookmark.as_str()))
    {
        names.reserve(name);
    }

    // Reserve manual choices before deriving names, even for a later item.
    // This also validates every override against a node in this precise plan.
    let mut pending = requested.clone();
    for (node, existing) in &changes {
        if node.parent_count > 1 || !node.elided_parents.is_empty() {
            return Err(ForgeError::Plan(format!(
                "{} does not have a linear history. Publish by bookmark or select a linear stack.",
                node.change_id
            )));
        }
        let Some(name) = pending.remove(&node.id) else {
            continue;
        };
        if let Some(bookmark) = existing {
            if name == *bookmark {
                continue;
            }
            return Err(ForgeError::Plan(format!(
                "{} already uses {bookmark}. Rename that bookmark separately.",
                node.change_id
            )));
        }
        if node.is_empty {
            return Err(ForgeError::Plan(format!(
                "{} is empty and needs no new branch.",
                node.change_id
            )));
        }
        jiji_core::jj::validate_branch(&name).map_err(|e| ForgeError::Plan(e.to_string()))?;
        if !names.available(&name) {
            return Err(ForgeError::Plan(format!(
                "Branch {name} conflicts with another bookmark, request or planned branch."
            )));
        }
        names.reserve(&name);
    }
    if let Some(id) = pending.keys().next() {
        return Err(ForgeError::Plan(format!(
            "No change {id} in this stack. Refresh the plan before naming a branch."
        )));
    }

    let mut planned = vec![];
    for (node, existing) in changes {
        if node.is_empty {
            if let Some(branch) = existing.filter(|n| prs.by_branch.contains_key(*n)) {
                return Err(ForgeError::Plan(format!(
                    "{} is empty and {branch} has an open request. Reconcile it before publishing each change.",
                    node.change_id
                )));
            }
            warnings.push(format!("Skipping empty change {}.", node.change_id));
            continue;
        }
        let name = if let Some(branch) = existing {
            branch.to_owned()
        } else if let Some(name) = requested.get(&node.id) {
            name.clone()
        } else {
            names.derive(node)?
        };
        planned.push(PlannedSegment {
            name,
            nodes: vec![node],
            create_at: existing.is_none().then(|| node.id.clone()),
        });
    }
    if planned.is_empty() {
        return Err(ForgeError::Plan(
            "There are no nonempty changes to publish.".into(),
        ));
    }
    Ok(planned)
}

/// Existing names and the directories they occupy. Repeated descriptions
/// advance a single suffix cursor instead of rescanning every bookmark.
#[derive(Default)]
struct Branches {
    refs: HashSet<String>,
    directories: HashSet<String>,
    next: HashMap<String, usize>,
}

impl Branches {
    fn reserve(&mut self, name: &str) {
        let key = name.to_ascii_lowercase();
        for (i, _) in key.match_indices('/') {
            self.directories.insert(key[..i].to_owned());
        }
        self.refs.insert(key);
    }

    fn available(&self, name: &str) -> bool {
        let key = name.to_ascii_lowercase();
        !self.refs.contains(&key)
            && !self.directories.contains(&key)
            && !key
                .match_indices('/')
                .any(|(i, _)| self.refs.contains(&key[..i]))
    }

    fn derive(&mut self, node: &GraphNode) -> Result<String, ForgeError> {
        let base = crate::naming::derive_branch_name(
            &node.description,
            &node.change_id,
            std::iter::empty(),
        );
        let mut attempt = *self.next.get(&base).unwrap_or(&1);
        loop {
            let name = if attempt == 1 {
                base.clone()
            } else {
                format!("{base}-{attempt}")
            };
            attempt += 1;
            if self.available(&name) {
                jiji_core::jj::validate_branch(&name)
                    .map_err(|e| ForgeError::Plan(e.to_string()))?;
                self.reserve(&name);
                self.next.insert(base, attempt);
                return Ok(name);
            }
        }
    }
}

/// A local layout of the new branches, including while disconnected.
/// Only a live, verified submit plan can be executed.
pub fn preview_series(
    stack: &crate::PublishStack,
    snapshot: &RepoSnapshot,
    prs: Option<&RepoPrState>,
    names: &BTreeMap<String, String>,
) -> Result<Vec<crate::StackSegment>, ForgeError> {
    let empty;
    let prs = if let Some(prs) = prs {
        prs
    } else {
        empty = RepoPrState::new(
            crate::PrStateReport {
                prs: vec![],
                truncated: false,
            },
            "",
        );
        &empty
    };
    let head = stack
        .submit_head
        .as_ref()
        .ok_or_else(|| ForgeError::Plan("Select a local change.".into()))?;
    let parts = crate::stacks::stack_segments(snapshot, prs, head).map_err(ForgeError::Plan)?;
    let rows = segments(snapshot, prs, parts, names, &mut vec![])?;
    let previous_by_name: HashMap<_, _> = stack
        .segments
        .iter()
        .filter_map(|row| row.bookmark.as_ref().map(|name| (name, row)))
        .collect();
    let mut base = stack.base.clone();
    Ok(rows
        .into_iter()
        .map(|row| {
            let change = row.nodes[0];
            let title = derive_title_body(&change.description, &row.name).0;
            let previous = previous_by_name.get(&row.name).copied();
            crate::StackSegment {
                base: std::mem::replace(&mut base, row.name.clone()),
                bookmark: Some(row.name),
                title,
                changes: vec![change.clone()],
                pr: previous.and_then(|s| s.pr.clone()),
                taken_over: previous.and_then(|s| s.taken_over.clone()),
            }
        })
        .collect())
}
