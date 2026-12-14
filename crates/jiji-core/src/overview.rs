//! Summarize mutable work without walking trees, loading diffs or touching
//! a working copy. Node order and lane ownership come from one snapshot.
use crate::review::{Progress, ReviewStore};
use crate::snapshot::{GraphNode, RepoSnapshot};
use crate::{BackendError, RepoBackend};
use serde::Serialize;
use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Checkout {
    pub name: String,
    pub path: Option<String>,
    pub depth: usize,
    pub stale: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Work {
    pub id: String,
    pub change_id: String,
    pub commit_id: String,
    pub title: String,
    pub timestamp: String,
    pub bookmarks: Vec<String>,
    pub attention: Vec<&'static str>,
    pub empty: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub review: Option<Progress>,
}

impl Work {
    /// Use the same operation that named the lane, even if another
    /// process has since rewritten this change. Never snapshot a checkout.
    pub fn read_review(
        &self,
        backend: &dyn RepoBackend,
        path: &Path,
        operation: &str,
        store: &ReviewStore,
        owner: &str,
        cancel: &AtomicBool,
    ) -> Result<Option<Progress>, BackendError> {
        if cancel.load(Ordering::Relaxed) {
            return Ok(None);
        }
        if operation.is_empty() || self.commit_id.is_empty() {
            return Err(BackendError::StalePreview);
        }
        let reader = backend
            .paged_diff(path, operation, None, &self.id, false)?
            .ok_or_else(|| {
                BackendError::SnapshotFailed("Local review is unavailable here.".into())
            })?;
        let found = reader.review_progress(store, owner, cancel)?;
        if found
            .as_ref()
            .is_some_and(|s| !s.commit_id.starts_with(&self.commit_id))
        {
            return Err(BackendError::StalePreview);
        }
        Ok(found)
    }
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Lane {
    pub id: String,
    pub title: String,
    pub behind: u32,
    pub base: Vec<Work>,
    pub workspaces: Vec<Checkout>,
    pub changes: Vec<Work>,
    pub attention: Vec<&'static str>,
}

fn entry(n: &GraphNode, checkout: bool) -> Work {
    let mut attention = Vec::new();
    if n.has_conflict {
        attention.push("conflict");
    }
    if n.is_divergent && !n.old_copies_held {
        attention.push("divergent");
    }
    if n.description.trim().is_empty() {
        attention.push(if n.is_empty && checkout {
            "empty checkout"
        } else {
            "undescribed"
        });
    }
    Work {
        id: n.id.clone(),
        change_id: n.change_id.clone(),
        commit_id: n.commit_id.clone(),
        title: n
            .description
            .lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(240)
            .collect(),
        timestamp: n.timestamp.clone(),
        bookmarks: n.bookmarks.clone(),
        attention,
        empty: n.is_empty,
        review: None,
    }
}

pub fn recorded_operation(snapshot: &RepoSnapshot) -> Option<&str> {
    snapshot
        .operations
        .iter()
        .find(|op| op.is_current)
        .or_else(|| snapshot.operations.first())
        .map(|op| op.id.as_str())
}

pub fn lanes(snapshot: &RepoSnapshot) -> Vec<Lane> {
    let nodes: HashMap<_, _> = snapshot.nodes.iter().map(|n| (&n.id, n)).collect();
    let mut owners = HashMap::new();
    for ws in &snapshot.workspaces {
        if let Some(id) = &ws.working_copy_node {
            owners.entry(id).or_insert_with(Vec::new).push(ws);
        }
    }
    snapshot
        .workstreams
        .iter()
        .filter_map(|stack| {
            let mut workspaces = Vec::new();
            let mut attention = Vec::new();
            let mut changes = Vec::new();
            let mut last = None;
            for id in &stack.node_ids {
                let Some(node) = nodes.get(id) else { continue };
                last = Some(node);
                if let Some(list) = owners.get(id) {
                    for ws in list {
                        workspaces.push(Checkout {
                            name: ws.name.clone(),
                            path: ws.path.clone(),
                            depth: changes.len(),
                            stale: ws.is_stale,
                        });
                        if ws.is_stale && !attention.contains(&"stale workspace") {
                            attention.push("stale workspace");
                        }
                    }
                }
                let item = entry(node, owners.contains_key(id));
                for &issue in &item.attention {
                    if !attention.contains(&issue) {
                        attention.push(issue);
                    }
                }
                changes.push(item);
            }
            let base: Vec<Work> = last?
                .parents
                .iter()
                .filter_map(|p| nodes.get(p))
                .map(|n| entry(n, false))
                .collect();
            let title = if stack.title == "Anonymous work" {
                let label = workspaces
                    .first()
                    .map(|w| format!("{}@", w.name))
                    .unwrap_or_else(|| changes[0].change_id.clone());
                if let Some(base) = base.first() {
                    let name = base.bookmarks.first().unwrap_or(&base.commit_id);
                    format!("{label} on {name}")
                } else {
                    label
                }
            } else {
                stack.title.clone()
            };
            Some(Lane {
                id: stack.id.clone(),
                title,
                behind: stack.behind_trunk,
                base,
                workspaces,
                changes,
                attention,
            })
        })
        .collect()
}

impl Lane {
    pub fn bookmarks(&self) -> String {
        self.changes
            .iter()
            .flat_map(|n| n.bookmarks.iter().cloned())
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn search_text(&self) -> String {
        let mut parts = vec![self.title.clone(), self.attention.join(" ")];
        for ws in &self.workspaces {
            parts.push(ws.name.clone());
        }
        for n in self.changes.iter().chain(&self.base) {
            parts.extend([
                n.id.clone(),
                n.change_id.clone(),
                n.commit_id.clone(),
                n.title.clone(),
                n.bookmarks.join(" "),
            ]);
        }
        parts.join(" ").to_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn attention_workspaces_and_bases_belong_to_their_own_chain() {
        let mut snapshot = crate::mock::mock_snapshot(std::path::Path::new("/example"));
        let last = snapshot.workstreams[0].node_ids.last().unwrap().clone();
        let depth = snapshot.workstreams[0].node_ids.len() - 1;
        snapshot.workspaces[0].working_copy_node = Some(last.clone());
        snapshot.workspaces[0].is_stale = true;
        let node = snapshot.nodes.iter_mut().find(|n| n.id == last).unwrap();
        node.description.clear();
        node.is_empty = false;
        node.has_conflict = true;
        node.is_divergent = true;
        let lanes = lanes(&snapshot);
        let lane = &lanes[0];
        for label in ["conflict", "divergent", "stale workspace", "undescribed"] {
            assert!(lane.attention.contains(&label), "{label}");
        }
        assert!(lane.workspaces.iter().any(|w| w.stale && w.depth == depth));
        assert!(!lane.base.is_empty());
        assert!(lane.search_text().contains(&last));
    }
}
