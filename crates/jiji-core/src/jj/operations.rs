//! Compare adjacent operation views without duplicating their bookmark maps.
use super::*;
use jj_lib::refs::{diff_named_ref_targets, diff_named_remote_refs};

// The full operation hash covers metadata, parents and view. Keep several
// tabs' worth of summaries, never the views or a lock across store reads.
pub(super) struct Cache(std::sync::Mutex<clru::CLruCache<OperationId, OperationItem>>);

impl Default for Cache {
    fn default() -> Self {
        Self(std::sync::Mutex::new(clru::CLruCache::new(
            std::num::NonZeroUsize::new(4 * MAX_OPERATIONS).unwrap(),
        )))
    }
}

impl Cache {
    pub(super) fn build(
        &self,
        repo: &Arc<ReadonlyRepo>,
    ) -> Result<Vec<OperationItem>, BackendError> {
        // Walking newest first, the last parent is usually the next operation.
        let mut last: Option<(ViewId, View)> = None;
        let mut operations = Vec::new();
        for op in
            blocking_iter(op_walk::walk_ancestors(&[repo.operation().clone()])).take(MAX_OPERATIONS)
        {
            let op = op.map_err(snapshot_err)?;
            let current = op.id() == repo.op_id();
            if let Some(mut item) = self.0.lock().unwrap().get(op.id()).cloned() {
                item.is_current = current;
                operations.push(item);
                continue;
            }
            let mut effects = Vec::new();
            // The root and operation merges have no single comparison base.
            if op.parent_ids().len() == 1 {
                let parent = pollster::block_on(op.parents())
                    .map_err(snapshot_err)?
                    .pop()
                    .expect("single parent");
                if parent.view_id() != op.view_id() {
                    let before = pollster::block_on(parent.view()).map_err(snapshot_err)?;
                    let loaded;
                    let after = match &last {
                        _ if op.view_id() == repo.operation().view_id() => repo.view(),
                        Some((id, view)) if id == op.view_id() => view,
                        _ => {
                            loaded = pollster::block_on(op.view()).map_err(snapshot_err)?;
                            &loaded
                        }
                    };
                    effects = op_effects(repo.store(), &before, after);
                    last = Some((parent.view_id().clone(), before));
                }
            }
            let more_effects = effects.len().saturating_sub(MAX_OP_EFFECTS) as u32;
            effects.truncate(MAX_OP_EFFECTS);
            let metadata = op.metadata();
            let item = OperationItem {
                id: short_operation_id(op.id()),
                description: metadata.description.clone(),
                timestamp: format_timestamp(&metadata.time.end),
                is_current: current,
                user: format!("{}@{}", metadata.username, metadata.hostname),
                workspace: metadata
                    .workspace_name
                    .as_ref()
                    .map(|name| name.as_str().to_owned()),
                is_snapshot: metadata.is_snapshot,
                effects,
                more_effects,
            };
            self.0.lock().unwrap().put(op.id().clone(), item.clone());
            operations.push(item);
        }
        Ok(operations)
    }
}

fn op_effects(store: &Arc<Store>, before: &View, after: &View) -> Vec<OpEffect> {
    let mut effects = Vec::new();
    let local = diff_named_ref_targets(before.local_bookmarks(), after.local_bookmarks());
    ref_effects(
        store,
        &mut effects,
        OpEffectKind::Bookmark,
        "moved",
        local.map(|(name, pair)| (name.as_str().to_owned(), pair)),
    );
    let remote =
        diff_named_remote_refs(before.all_remote_bookmarks(), after.all_remote_bookmarks()).filter(
            |(s, (a, b))| s.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO && a.target != b.target,
        );
    ref_effects(
        store,
        &mut effects,
        OpEffectKind::RemoteBookmark,
        "updated",
        remote.map(|(s, (a, b))| {
            (
                format!("{}@{}", s.name.as_str(), s.remote.as_str()),
                (&a.target, &b.target),
            )
        }),
    );

    let wc = |label| OpEffect {
        kind: OpEffectKind::WorkingCopy,
        label,
    };
    for (name, id) in after.wc_commit_ids() {
        match before.get_wc_commit_id(name) {
            None => effects.push(wc(format!("workspace {} added", name.as_str()))),
            Some(old) if old != id && change_key(store, old) != change_key(store, id) => {
                effects.push(wc(if name.as_str() == "default" {
                    "working copy moved".to_owned()
                } else {
                    format!("{} working copy moved", name.as_str())
                }));
            }
            _ => {}
        }
    }
    for name in before.wc_commit_ids().keys() {
        if after.get_wc_commit_id(name).is_none() {
            effects.push(wc(format!("workspace {} forgotten", name.as_str())));
        }
    }
    effects
}

fn ref_effects<'a>(
    store: &Arc<Store>,
    effects: &mut Vec<OpEffect>,
    kind: OpEffectKind,
    moved: &str,
    diff: impl Iterator<Item = (String, (&'a RefTarget, &'a RefTarget))>,
) {
    let keys = |target: &RefTarget| {
        target
            .present_adds()
            .map(|id| change_key(store, id))
            .collect::<BTreeSet<_>>()
    };
    let mut deleted = Vec::new();
    for (name, (before, after)) in diff {
        let verb = if before.is_absent() {
            "created"
        } else if after.is_absent() {
            deleted.push(OpEffect {
                kind,
                label: format!("{name} deleted"),
            });
            continue;
        } else if before.present_adds().eq(after.present_adds()) {
            continue;
        } else if after.present_adds().nth(1).is_some() {
            "conflicted"
        } else if keys(before) != keys(after) {
            moved
        } else {
            continue; // Same change rewritten in place.
        };
        effects.push(OpEffect {
            kind,
            label: format!("{name} {verb}"),
        });
    }
    effects.extend(deleted);
}

/// Old operations may reference garbage-collected commits.
fn change_key(store: &Arc<Store>, id: &CommitId) -> String {
    store
        .get_commit(id)
        .map(|commit| commit.change_id().hex())
        .unwrap_or_else(|_| id.hex())
}
