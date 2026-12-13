//! Build the selected graph, workstreams and bookmark states from a single repo view.

use super::*;

pub(super) fn build_snapshot(
    workspace: &Workspace,
    repo: &Arc<ReadonlyRepo>,
    requested: Option<&SnapshotView>,
    extra: usize,
    operations: &operations::Cache,
) -> Result<RepoSnapshot, BackendError> {
    let repo_ref: &dyn Repo = repo.as_ref();
    let configured = workspace
        .settings()
        .get_string("revsets.log")
        .ok()
        .filter(|v| !v.trim().is_empty());
    let mut view_choice = requested.unwrap_or(if configured.is_some() {
        &SnapshotView::Configured
    } else {
        &SnapshotView::Workstreams
    });
    let view = repo.view();
    let store = repo.store();

    let wc_commit_id = view.get_wc_commit_id(workspace.workspace_name()).cloned();
    let trunk = resolve_trunk(workspace, repo_ref)?;

    // jj's mutable set: everything visible that is not an ancestor of
    // `immutable_heads()` (or the root). The expression comes from the
    // user's revset aliases, so custom immutability config behaves exactly
    // like the CLI — and mutations are gated by the same expression. Every
    // view computes it: it decides node kinds and workstreams even when the
    // lens draws something else.
    let immutable_heads = immutable_heads_expression(workspace, repo_ref)?;
    let mutable_expr: Arc<ResolvedRevsetExpression> = RevsetExpression::visible_heads()
        .ancestors()
        .minus(&immutable_heads.union(&RevsetExpression::root()).ancestors());
    // The user's own changes that someone else's branch holds: immutable
    // to jj, and still work in progress here. They are drawn and grouped
    // with the mutable set, so a stack does not vanish from the default
    // view the moment a fetch brings a branch that was pushed on top of
    // it; their kind stays immutable.
    let held_expr = held_expression(workspace, repo_ref)?;
    let own_expr = match &held_expr {
        Some(held) => mutable_expr.union(held),
        None => mutable_expr.clone(),
    };
    // Topological order, children before parents.
    let (mut own_ids, own_truncated) = capped_revisions(
        own_expr.clone(),
        repo_ref,
        if view_choice.includes_all_workstreams() {
            MAX_MUTABLE_NODES.saturating_add(extra)
        } else {
            MAX_MUTABLE_NODES
        },
    )?;

    // The view lens: commits drawn beyond (or instead of) the mutable set.
    // Presets are ordinary revsets parsed with the user's alias context, so
    // `trunk()` and `mine()` mean exactly what they mean in the CLI.
    let (extra_ids, extra_truncated) = if let Some(text) = view_revset_text(view_choice, configured)
    {
        match resolve_revset_text(workspace, repo_ref, &text) {
            Ok(expr) => capped_revisions(expr, repo_ref, MAX_VIEW_NODES.saturating_add(extra))?,
            // Never make a repository inaccessible on startup because
            // revsets.log refers to a bookmark that has since gone away.
            Err(err) if requested.is_none() => {
                tracing::warn!(%err, "revsets.log is unavailable, using Workstreams");
                view_choice = &SnapshotView::Workstreams;
                (Vec::new(), false)
            }
            Err(err) => return Err(BackendError::RevsetInvalid(err)),
        }
    } else {
        (Vec::new(), false)
    };
    let truncated = extra_truncated || (view_choice.includes_all_workstreams() && own_truncated);

    // Commits the graph draws as first-class rows. Lens views that replace
    // the default set still pin the working copy — the "where am I" anchor
    // never disappears.
    let mut drawn_ids: Vec<CommitId> = Vec::new();
    let mut drawn_set: HashSet<CommitId> = HashSet::new();
    {
        let mut draw = |id: &CommitId| {
            if drawn_set.insert(id.clone()) {
                drawn_ids.push(id.clone());
            }
        };
        if view_choice.includes_all_workstreams() {
            own_ids.iter().for_each(&mut draw);
        }
        if let Some(wc) = &wc_commit_id {
            draw(wc);
        }
        extra_ids.iter().for_each(&mut draw);
    }
    let drawn_commits: Vec<Commit> = drawn_ids
        .iter()
        .map(|id| store.get_commit(id).map_err(snapshot_err))
        .collect::<Result<_, _>>()?;

    // Immutable commits the drawn work sits on (usually trunk). They give
    // the stack a visual base without dragging in deep history.
    let mut base_ids: Vec<CommitId> = Vec::new();
    let mut seen_bases: HashSet<CommitId> = HashSet::new();
    let add_base = |id: &CommitId, seen: &mut HashSet<CommitId>, out: &mut Vec<CommitId>| {
        if !drawn_set.contains(id) && seen.insert(id.clone()) {
            out.push(id.clone());
        }
    };
    for commit in &drawn_commits {
        for parent in commit.parent_ids() {
            add_base(parent, &mut seen_bases, &mut base_ids);
        }
    }
    if let Some(trunk) = &trunk {
        add_base(&trunk.target, &mut seen_bases, &mut base_ids);
    }
    let base_commits: Vec<Commit> = base_ids
        .iter()
        .map(|id| store.get_commit(id).map_err(snapshot_err))
        .collect::<Result<_, _>>()?;

    // A display cap limits rows. Mutability still comes from jj for
    // every commit drawn by a lens, as a base, or as the working copy.
    let members = |expr: &Arc<ResolvedRevsetExpression>| {
        let ids = own_ids
            .iter()
            .chain(&drawn_ids)
            .chain(&base_ids)
            .cloned()
            .collect();
        all_revisions::<HashSet<_>>(RevsetExpression::commits(ids).intersection(expr), repo_ref)
    };
    let held_set = held_expr
        .as_ref()
        .map(members)
        .transpose()?
        .unwrap_or_default();
    let mut own_set: HashSet<CommitId> = own_ids.iter().cloned().collect();
    let mutable_set = if own_truncated {
        members(&mutable_expr)?
    } else {
        own_set.difference(&held_set).cloned().collect()
    };
    if let Some(wc) = &wc_commit_id {
        if (mutable_set.contains(wc) || held_set.contains(wc)) && own_set.insert(wc.clone()) {
            own_ids.push(wc.clone());
        }
    }
    let own_commits: Vec<Commit> = own_ids
        .iter()
        .map(|id| store.get_commit(id).map_err(snapshot_err))
        .collect::<Result<_, _>>()?;
    let mutable_commits: Vec<Commit> = own_commits
        .iter()
        .filter(|commit| mutable_set.contains(commit.id()))
        .cloned()
        .collect();

    // Short display ids, computed once per commit. Commits of a divergent
    // change key by commit id so every node id stays unique (`GraphNode::id`).
    // Undrawn mutable commits are included: workstream summaries and
    // conflict items still name them under lens views that hide them.
    let mut change_ids: HashMap<CommitId, String> = HashMap::new();
    let mut divergent: HashSet<CommitId> = HashSet::new();
    for commit in drawn_commits
        .iter()
        .chain(&base_commits)
        .chain(own_commits.iter().filter(|c| !drawn_set.contains(c.id())))
    {
        if is_divergent(repo_ref, commit) {
            divergent.insert(commit.id().clone());
        }
        change_ids.insert(commit.id().clone(), node_id(repo_ref, commit));
    }

    // Divergence the user cannot resolve: the other commits of the
    // change are all someone else's to keep (see `old_copies_held`).
    let mut old_copies_held: HashSet<CommitId> = HashSet::new();
    for commit in own_commits.iter().filter(|c| divergent.contains(c.id())) {
        let others: Vec<CommitId> =
            pollster::block_on(repo_ref.resolve_change_id(commit.change_id()))
                .map_err(snapshot_err)?
                .map(|targets| {
                    targets
                        .visible_with_offsets()
                        .map(|(_, id)| id.clone())
                        .filter(|id| id != commit.id())
                        .collect()
                })
                .unwrap_or_default();
        if others.is_empty() || others.iter().any(|id| own_set.contains(id)) {
            continue;
        }
        // Trunk and tags can hold copies too. When the workstream list
        // was capped, another local copy may also be outside that list.
        let settled = settled_expression(workspace, repo_ref)?;
        let local_or_settled = if own_truncated { own_expr.union(&settled) } else { settled };
        let only_remote_copies = RevsetExpression::commits(others)
            .intersection(&local_or_settled)
            .evaluate(repo_ref)
            .map_err(snapshot_err)?
            .is_empty()
            .block_on()
            .map_err(snapshot_err)?;
        if only_remote_copies {
            old_copies_held.insert(commit.id().clone());
        }
    }

    let elided_links = elided_base_links(repo_ref, &base_commits, &change_ids);

    // Git tags keyed by target commit (colocated repos import them as local
    // tags). Read-only markers; a conflicted tag (concurrent imports moved
    // it two ways) surfaces on every candidate commit rather than hiding.
    let mut commit_tags: HashMap<CommitId, Vec<String>> = HashMap::new();
    for (name, target) in view.local_tags() {
        for id in target.present_adds() {
            commit_tags
                .entry(id.clone())
                .or_default()
                .push(name.as_str().to_owned());
        }
    }

    let commit_remote_bookmarks = remote_bookmarks_by_commit(view);

    // Node kinds stay honest under every lens: commits outside the mutable
    // set (landed work, teammates' branches) render — and gate actions — as
    // the immutable context they are, while a mutable commit a lens only
    // pulls in as a base (the pinned working copy's parent) keeps reading
    // as mutable.
    let nodes: Vec<GraphNode> = drawn_commits
        .iter()
        .chain(&base_commits)
        .map(|commit| {
            let kind = match wc_node_kind(commit.id(), &wc_commit_id) {
                NodeKind::WorkingCopy => NodeKind::WorkingCopy,
                _ if mutable_set.contains(commit.id()) => NodeKind::Mutable,
                _ => NodeKind::Immutable,
            };
            graph_node(
                repo_ref,
                view,
                commit,
                kind,
                held_set.contains(commit.id()),
                old_copies_held.contains(commit.id()),
                &trunk,
                &change_ids,
                &divergent,
                &elided_links,
                &commit_tags,
                &commit_remote_bookmarks,
            )
        })
        .collect();

    // Held changes group like mutable ones: a stack is one workstream
    // whether or not someone else's branch sits on part of it.
    let workstreams = build_workstreams(
        repo_ref,
        view,
        &own_commits,
        &own_set,
        &wc_commit_id,
        &trunk,
        &change_ids,
    );

    let mut conflicts = conflicts::inbox(&mutable_commits, wc_commit_id.as_ref(), &change_ids);
    let bookmarks = build_bookmarks(repo_ref, &trunk, &mut conflicts, &mut change_ids)?;
    let operations = operations.build(repo)?;

    let current_name = workspace.workspace_name().as_str().to_owned();
    let staleness = current_workspace_staleness(workspace, repo)?;
    if staleness != Staleness::Fresh {
        let summary = match staleness {
            Staleness::OperationLost => {
                "This workspace's working copy was last updated by an operation the repo \
                 no longer has; recovering saves its files in a new commit"
                    .to_owned()
            }
            _ => "This workspace is stale: the repo has moved since its working copy \
                  was last updated"
                .to_owned(),
        };
        conflicts.push(ConflictItem {
            id: format!("workspace-{current_name}"),
            kind: ConflictKind::StaleWorkspace,
            summary,
            node_id: wc_commit_id.as_ref().and_then(|id| change_ids.get(id).cloned()),
            paths: Vec::new(),
            more_paths: 0,
            inherited: Default::default(),
            targets: Vec::new(),
            workspace: Some(current_name.clone()),
        });
    }

    let workspace_store = repo.loader().workspace_store();
    let workspaces = view
        .wc_commit_ids()
        .iter()
        .map(|(name, commit_id)| WorkspaceSummary {
            name: name.as_str().to_owned(),
            is_default: name.as_str() == "default",
            is_current: name.as_str() == current_name,
            // Sibling workspaces' staleness is undetectable from here (see
            // `current_workspace_staleness`); theirs stays `false`.
            is_stale: name.as_str() == current_name && staleness != Staleness::Fresh,
            working_copy_node: node_id_for(repo_ref, commit_id, &mut change_ids).ok(),
            // As `jj workspace list` reads it: a store it cannot read
            // leaves the folder unknown rather than failing the list.
            path: workspace_store
                .get_workspace_path(name)
                .ok()
                .flatten()
                .map(|path| path.display().to_string()),
        })
        .collect();

    // Both are drawn whatever the view: trunk's target is always a base,
    // and so is the parent of the pinned working copy.
    let trunk_target = trunk
        .as_ref()
        .and_then(|trunk| change_ids.get(&trunk.target).cloned());
    let working_copy_stands_for = drawn_commits
        .iter()
        .find(|commit| Some(commit.id()) == wc_commit_id.as_ref())
        .and_then(|wc| disposable_working_copy_parent(repo_ref, workspace.workspace_name(), wc))
        .and_then(|parent| change_ids.get(&parent).cloned());

    let repo_path = workspace.workspace_root().display().to_string();
    let repo_name = workspace
        .workspace_root()
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| repo_path.clone());

    let git_remotes = git_remotes(store);
    let gerrit = super::gerrit::detect(
        workspace.settings(),
        &git_remotes,
        trunk.as_ref().map(|t| t.name.as_str()),
    );
    Ok(RepoSnapshot {
        repo_path,
        repo_name,
        backend: "jj-lib".to_owned(),
        view: view_choice.clone(),
        truncated,
        trunk_bookmark: trunk.as_ref().map(|t| t.name.clone()).unwrap_or_default(),
        working_copy: wc_commit_id
            .as_ref()
            .and_then(|id| change_ids.get(id).cloned())
            .unwrap_or_default(),
        workspaces,
        workstreams,
        nodes,
        bookmarks,
        git_remotes,
        gerrit,
        conflicts,
        operations,
        resolve_tool: crate::merge_tool::available_tool_name(workspace.settings()),
        taken_over: taken::taken_over_in_view(workspace, view),
        trunk_target,
        working_copy_stands_for,
    })
}

/// The one parent a disposable working copy stands for
/// (`RepoSnapshot::working_copy_stands_for`), or `None` when leaving the
/// working copy would keep it. The test is jj's own, which jj-lib keeps
/// private (`MutableRepo::maybe_abandon_wc_commit`, 0.45): the commit is
/// discardable (empty, with no description), nothing else refers to it
/// (another workspace, a local bookmark, a local tag), and it is a head,
/// so no child rests on it, drawn or not. A merge has no one parent to
/// stand for, and standing for the root would start work on nothing.
fn disposable_working_copy_parent(
    repo: &dyn Repo,
    workspace_name: &WorkspaceName,
    wc: &Commit,
) -> Option<CommitId> {
    let view = repo.view();
    let [parent] = wc.parent_ids() else {
        return None;
    };
    if parent == repo.store().root_commit_id()
        || !wc.description().is_empty()
        || !view.heads().contains(wc.id())
    {
        return None;
    }
    let referenced = view
        .wc_commit_ids()
        .iter()
        .filter(|&(name, _)| name != workspace_name)
        .map(|(_, id)| id)
        .chain(view.local_bookmarks().flat_map(|(_, target)| target.present_adds()))
        .chain(view.local_tags().flat_map(|(_, target)| target.present_adds()))
        .any(|id| id == wc.id());
    (!referenced && commit_is_empty(repo, wc)).then(|| parent.clone())
}

/// Remote bookmarks by the commit they are on, each as `name@remote`, in
/// the order `GraphNode::remote_bookmarks` promises. jj's `git` remote is
/// left out. A conflicted remote bookmark is listed on every commit it
/// may be on, as a conflicted tag is.
fn remote_bookmarks_by_commit(view: &View) -> HashMap<CommitId, Vec<String>> {
    let mut refs: Vec<_> = view
        .all_remote_bookmarks()
        .filter(|(symbol, _)| symbol.remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO)
        .map(|(symbol, reference)| (symbol.name.as_str(), symbol.remote.as_str(), reference))
        .collect();
    refs.sort_by_key(|&(name, remote, _)| (name, remote_rank(remote), remote));
    let mut by_commit: HashMap<CommitId, Vec<String>> = HashMap::new();
    for (name, remote, reference) in refs {
        for id in reference.target.present_adds() {
            by_commit
                .entry(id.clone())
                .or_default()
                .push(format!("{name}@{remote}"));
        }
    }
    by_commit
}

/// The revset a view lens draws, or `None` for the default pipeline. The
/// expressions are parsed with the user's alias context, so `trunk()` and
/// `immutable_heads()` overrides apply exactly as in the CLI.
fn view_revset_text(view: &SnapshotView, configured: Option<String>) -> Option<String> {
    match view {
        SnapshotView::Workstreams => None,
        SnapshotView::Configured => Some(configured.unwrap_or_else(|| {
            "present(@) | ancestors(immutable_heads().., 2) | trunk()".to_owned()
        })),
        // Every bookmarked line of work, local or remote, back to where it
        // left trunk. The trunk guard is `present()` so bookmarkless repos
        // still answer.
        SnapshotView::Team => {
            Some("::(remote_bookmarks() | bookmarks()) ~ ::present(trunk())".to_owned())
        }
        SnapshotView::Recent => Some(r#"committer_date(after:"2 weeks ago")"#.to_owned()),
        SnapshotView::Mine => Some("mine()".to_owned()),
        SnapshotView::Trunk => Some("::present(trunk())".to_owned()),
        SnapshotView::All => Some("all()".to_owned()),
        SnapshotView::Custom { revset } => Some(revset.clone()),
    }
}

/// Look one commit past the last displayed row to distinguish a full
/// page from a partial history.
fn capped_revisions(
    expr: Arc<ResolvedRevsetExpression>,
    repo: &dyn Repo,
    limit: usize,
) -> Result<(Vec<CommitId>, bool), BackendError> {
    let mut ids = collect_revset(expr, repo, limit.saturating_add(1))?;
    let truncated = ids.len() > limit;
    ids.truncate(limit);
    Ok((ids, truncated))
}

fn wc_node_kind(commit_id: &CommitId, wc_commit_id: &Option<CommitId>) -> NodeKind {
    if Some(commit_id) == wc_commit_id.as_ref() {
        NodeKind::WorkingCopy
    } else {
        NodeKind::Mutable
    }
}

/// The closest visible ancestor(s) for bases whose direct parents fall
/// outside the snapshot: these become jj's `~` elided-history links, so the
/// trunk line renders as one connected spine instead of disconnected
/// islands.
fn elided_base_links(
    repo: &dyn Repo,
    base_commits: &[Commit],
    change_ids: &HashMap<CommitId, String>,
) -> HashMap<CommitId, Vec<String>> {
    let mut links = HashMap::new();
    if base_commits.len() > MAX_LINKED_BASES {
        tracing::warn!(
            bases = base_commits.len(),
            limit = MAX_LINKED_BASES,
            "too many bases; skipping elided-history links"
        );
        return links;
    }
    for base in base_commits {
        if base
            .parent_ids()
            .iter()
            .any(|id| change_ids.contains_key(id))
        {
            continue; // a drawn parent already connects this base
        }
        let ancestors: Vec<&Commit> = base_commits
            .iter()
            .filter(|c| c.id() != base.id() && is_ancestor(repo, c.id(), base.id()))
            .collect();
        // Keep only the maximal ancestors: drop any that another candidate
        // sits above on the way to this base.
        let closest: Vec<String> = ancestors
            .iter()
            .filter(|c| {
                !ancestors
                    .iter()
                    .any(|d| d.id() != c.id() && is_ancestor(repo, c.id(), d.id()))
            })
            .filter_map(|c| change_ids.get(c.id()).cloned())
            .collect();
        if !closest.is_empty() {
            links.insert(base.id().clone(), closest);
        }
    }
    links
}

#[allow(clippy::too_many_arguments)]
fn graph_node(
    repo: &dyn Repo,
    view: &View,
    commit: &Commit,
    kind: NodeKind,
    held: bool,
    old_copies_held: bool,
    trunk: &Option<TrunkRef>,
    change_ids: &HashMap<CommitId, String>,
    divergent: &HashSet<CommitId>,
    elided_links: &HashMap<CommitId, Vec<String>>,
    commit_tags: &HashMap<CommitId, Vec<String>>,
    commit_remote_bookmarks: &HashMap<CommitId, Vec<String>>,
) -> GraphNode {
    let mut bookmarks: Vec<String> = view
        .local_bookmarks_for_commit(commit.id())
        .map(|(name, _)| name.as_str().to_owned())
        .collect();
    if let Some(trunk) = trunk {
        if &trunk.target == commit.id() && !bookmarks.iter().any(|b| b == &trunk.name) {
            bookmarks.insert(0, trunk.name.clone());
        }
    }

    // Parents are limited to commits the snapshot draws; emptiness only
    // matters for the part of the graph that is still worked on, so bases
    // skip the extra tree loads.
    let is_base = kind == NodeKind::Immutable && !held;
    let parents = commit
        .parent_ids()
        .iter()
        .filter_map(|id| change_ids.get(id).cloned())
        .collect();
    let is_empty = !is_base && commit_is_empty(repo, commit);
    let author_name = author_display(commit);

    GraphNode {
        id: change_ids
            .get(commit.id())
            .cloned()
            .unwrap_or_else(|| node_id(repo, commit)),
        change_id: short_change_id(repo, commit),
        commit_id: short_commit_id(repo, commit.id()),
        description: commit.description().trim().to_owned(),
        author: author_name,
        timestamp: format_timestamp(&commit.committer().timestamp),
        kind,
        parents,
        elided_parents: elided_links.get(commit.id()).cloned().unwrap_or_default(),
        bookmarks,
        tags: commit_tags.get(commit.id()).cloned().unwrap_or_default(),
        is_empty,
        has_conflict: commit.has_conflict(),
        is_divergent: divergent.contains(commit.id()),
        held,
        old_copies_held,
        remote_bookmarks: commit_remote_bookmarks
            .get(commit.id())
            .cloned()
            .unwrap_or_default(),
        parent_count: commit.parent_ids().len() as u32,
    }
}

#[allow(clippy::too_many_arguments)]
fn build_workstreams(
    repo: &dyn Repo,
    view: &View,
    mutable_commits: &[Commit],
    mutable_set: &HashSet<CommitId>,
    wc_commit_id: &Option<CommitId>,
    trunk: &Option<TrunkRef>,
    change_ids: &HashMap<CommitId, String>,
) -> Vec<WorkstreamSummary> {
    let by_id: HashMap<&CommitId, &Commit> =
        mutable_commits.iter().map(|c| (c.id(), c)).collect();
    let mut has_mutable_child: HashSet<&CommitId> = HashSet::new();
    for commit in mutable_commits {
        for parent in commit.parent_ids() {
            if mutable_set.contains(parent) {
                has_mutable_child.insert(parent);
            }
        }
    }

    // `mutable_commits` is child-before-parent, so heads come out newest-ish
    // first, matching how the sidebar should rank sibling stacks.
    let heads = mutable_commits
        .iter()
        .filter(|c| !has_mutable_child.contains(c.id()));

    let mut claimed: HashSet<CommitId> = HashSet::new();
    let mut workstreams = Vec::new();
    // Keep each existing head's chain first. A merge can leave its other
    // parent unclaimed even though that parent has a mutable child.
    for head in heads.chain(mutable_commits) {
        if claimed.contains(head.id()) {
            continue;
        }
        let mut chain: Vec<&Commit> = Vec::new();
        let mut cursor = head;
        loop {
            chain.push(cursor);
            claimed.insert(cursor.id().clone());
            let next = cursor
                .parent_ids()
                .iter()
                .find(|id| mutable_set.contains(*id) && !claimed.contains(*id))
                .and_then(|id| by_id.get(id));
            match next {
                Some(commit) => cursor = commit,
                None => break,
            }
        }

        let bookmark = chain.iter().find_map(|commit| {
            view.local_bookmarks_for_commit(commit.id())
                .map(|(name, _)| name.as_str().to_owned())
                .next()
        });
        let title = bookmark
            .as_deref()
            .map(title_from_bookmark)
            .or_else(|| {
                chain.iter().find_map(|commit| {
                    let line = commit.description().lines().next().unwrap_or("").trim();
                    (!line.is_empty()).then(|| line.to_owned())
                })
            })
            .unwrap_or_else(|| "Anonymous work".to_owned());

        let is_active = wc_commit_id
            .as_ref()
            .is_some_and(|wc| chain.iter().any(|c| c.id() == wc));
        let head_short = change_ids
            .get(head.id())
            .cloned()
            .unwrap_or_else(|| short_change_id(repo, head));

        workstreams.push(WorkstreamSummary {
            id: format!("ws-{head_short}"),
            title,
            node_ids: chain
                .iter()
                .filter_map(|c| change_ids.get(c.id()).cloned())
                .collect(),
            bookmark,
            is_active,
            behind_trunk: trunk
                .as_ref()
                .map(|t| count_behind(repo, head.id(), &t.target))
                .unwrap_or(0),
        });
    }

    workstreams.sort_by_key(|ws| !ws.is_active);
    workstreams
}

fn count_behind(repo: &dyn Repo, head: &CommitId, trunk: &CommitId) -> u32 {
    let expr: Arc<ResolvedRevsetExpression> = RevsetExpression::commits(vec![head.clone()])
        .range(&RevsetExpression::commits(vec![trunk.clone()]));
    match expr.evaluate(repo) {
        Ok(revset) => revset
            .iter_blocking()
            .take(MAX_BEHIND_COUNT)
            .filter(|id| id.is_ok())
            .count() as u32,
        Err(_) => 0,
    }
}

fn title_from_bookmark(name: &str) -> String {
    let spaced = name.replace(['-', '_'], " ");
    let mut chars = spaced.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => spaced,
    }
}

fn build_bookmarks(
    repo: &dyn Repo,
    trunk: &Option<TrunkRef>,
    conflicts: &mut Vec<ConflictItem>,
    change_ids: &mut HashMap<CommitId, String>,
) -> Result<Vec<BookmarkState>, BackendError> {
    let view = repo.view();
    let trunk_name = trunk.as_ref().map(|t| t.name.as_str());
    let mut bookmarks = Vec::new();

    // Which targets trunk already contains, for every bookmark in one walk
    // over trunk's ancestry: an ancestry check per bookmark walks history
    // from trunk each time, which a repo with thousands of remote branches
    // cannot afford on every refresh.
    let merged: HashSet<CommitId> = match trunk {
        Some(trunk) => {
            let targets: Vec<CommitId> = view
                .bookmarks()
                .flat_map(|(_, targets)| {
                    let remote_ids = targets
                        .remote_refs
                        .into_iter()
                        .filter(|(remote, _)| *remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO)
                        .flat_map(|(_, remote_ref)| remote_ref.target.present_adds());
                    targets.local_target.present_adds().chain(remote_ids)
                })
                .cloned()
                .collect();
            let expr: Arc<ResolvedRevsetExpression> = RevsetExpression::commits(targets)
                .intersection(&RevsetExpression::commit(trunk.target.clone()).ancestors());
            let revset = expr.evaluate(repo).map_err(snapshot_err)?;
            revset
                .iter_blocking()
                .collect::<Result<_, _>>()
                .map_err(snapshot_err)?
        }
        None => HashSet::new(),
    };

    // Target-commit facts every entry carries: merged-into-trunk (deleting
    // is cleanup, not loss) and display metadata for surfaces that render
    // bookmarks without the commit drawn (the bookmarks manager). Trunk's
    // own bookmark never reads as merged — callers mask it by `is_trunk`.
    let target_facts =
        |id: &CommitId| -> Result<(bool, String, String, String), BackendError> {
            let is_merged = merged.contains(id);
            let commit = repo.store().get_commit(id).map_err(snapshot_err)?;
            Ok((
                is_merged,
                commit
                    .description()
                    .lines()
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_owned(),
                author_display(&commit),
                format_timestamp(&commit.committer().timestamp),
            ))
        };

    for (name, targets) in view.bookmarks() {
        let local_target = targets.local_target;

        // Remote refs the local entry does not summarize: every remote ref
        // when no local bookmark exists (a teammate's work, or leftovers to
        // clean up), and *untracked* refs even beside a local one — jj
        // treats those as independent refs, and they may point anywhere.
        // One entry per remote; jj's hidden colocated `git` remote is
        // excluded like everywhere else.
        for (remote, remote_ref) in &targets.remote_refs {
            if *remote == REMOTE_NAME_FOR_LOCAL_GIT_REPO {
                continue;
            }
            let tracked = remote_ref.state == RemoteRefState::Tracked;
            if local_target.is_present() && tracked {
                continue;
            }
            let Some(remote_id) = remote_ref.target.present_adds().next() else {
                continue;
            };
            let (is_merged, target_description, target_author, target_timestamp) =
                target_facts(remote_id)?;
            // A same-name local entry claims trunk; only a truly
            // remote-only ref can be the trunk entry.
            let is_trunk = local_target.is_absent()
                && Some(name.as_str()) == trunk_name
                && trunk
                    .as_ref()
                    .is_some_and(|t| t.remote.as_deref() == Some(remote.as_str()));
            bookmarks.push(BookmarkState {
                name: name.as_str().to_owned(),
                target: node_id_for(repo, remote_id, change_ids)?,
                remote: Some(remote.as_str().to_owned()),
                sync: SyncState::RemoteOnly,
                is_trunk,
                is_local: false,
                tracked,
                is_merged: is_merged && !is_trunk,
                target_description,
                target_author,
                target_timestamp,
                remote_has_unmerged: false,
            });
        }
        if local_target.is_absent() {
            continue;
        }
        if !local_target.is_resolved() {
            let targets = local_target
                .present_adds()
                .map(|id| node_id_for(repo, id, change_ids))
                .collect::<Result<Vec<_>, _>>()?;
            conflicts.push(ConflictItem::bookmark(name.as_str(), targets));
        }
        let Some(local_id) = local_target.present_adds().next() else {
            continue;
        };

        let tracked_remote = targets
            .remote_refs
            .iter()
            .filter(|(remote, remote_ref)| {
                *remote != REMOTE_NAME_FOR_LOCAL_GIT_REPO
                    && remote_ref.state == RemoteRefState::Tracked
                    && remote_ref.target.is_present()
            })
            .min_by_key(|(remote, _)| (remote_rank(remote.as_str()), remote.as_str().to_owned()));

        let (remote, sync, remote_has_unmerged) = match tracked_remote {
            None => (None, SyncState::LocalOnly, false),
            Some((remote, remote_ref)) => {
                let sync = if local_target.is_resolved() && remote_ref.target.is_resolved() {
                    classify_sync(repo, local_id, remote_ref.target.present_adds().next())
                } else {
                    SyncState::Diverged
                };
                // Only a bookmark behind or beside its remote can lack a
                // commit of the remote's; the others skip the walk.
                let unmerged = matches!(sync, SyncState::Behind | SyncState::Diverged)
                    && remote_has_unmerged(repo, local_target, &remote_ref.target)?;
                (Some(remote.as_str().to_owned()), sync, unmerged)
            }
        };

        let (is_merged, target_description, target_author, target_timestamp) =
            target_facts(local_id)?;
        let is_trunk = Some(name.as_str()) == trunk_name;
        bookmarks.push(BookmarkState {
            name: name.as_str().to_owned(),
            target: node_id_for(repo, local_id, change_ids)?,
            tracked: remote.is_some(),
            remote,
            sync,
            is_trunk,
            is_local: true,
            is_merged: is_merged && !is_trunk,
            target_description,
            target_author,
            target_timestamp,
            remote_has_unmerged,
        });
    }

    // A trunk no bookmark entry claimed (e.g. its remote ref sits behind a
    // conflicted local target) still needs an entry: the UI finds the trunk
    // node through it.
    if let Some(trunk) = trunk {
        if !bookmarks.iter().any(|b| b.is_trunk) {
            let (_, target_description, target_author, target_timestamp) =
                target_facts(&trunk.target)?;
            bookmarks.push(BookmarkState {
                name: trunk.name.clone(),
                target: node_id_for(repo, &trunk.target, change_ids)?,
                remote: trunk.remote.clone(),
                sync: SyncState::Synced,
                is_trunk: true,
                is_local: false,
                tracked: true,
                is_merged: false,
                target_description,
                target_author,
                target_timestamp,
                remote_has_unmerged: false,
            });
        }
    }

    Ok(bookmarks)
}

/// Whether the remote's branch holds a commit the local bookmark lacks
/// (`BookmarkState::remote_has_unmerged`): one in the remote target's
/// history, outside the local target's, that is still visible. A commit
/// rewritten or abandoned here is hidden, and the remote keeping its old
/// version is what every push of rewritten work replaces; a commit someone
/// else pushed and a fetch brought is visible until it is in the
/// bookmark's history or thrown away.
fn remote_has_unmerged(
    repo: &dyn Repo,
    local: &RefTarget,
    remote: &RefTarget,
) -> Result<bool, BackendError> {
    let local_ids: Vec<CommitId> = local.present_adds().cloned().collect();
    let remote_ids: Vec<CommitId> = remote.present_adds().cloned().collect();
    let only_on_remote: Arc<ResolvedRevsetExpression> = RevsetExpression::commits(local_ids)
        .range(&RevsetExpression::commits(remote_ids))
        .intersection(&RevsetExpression::visible_heads().ancestors());
    let revset = only_on_remote.evaluate(repo).map_err(snapshot_err)?;
    Ok(!revset.is_empty().block_on().map_err(snapshot_err)?)
}

fn classify_sync(repo: &dyn Repo, local_id: &CommitId, remote_id: Option<&CommitId>) -> SyncState {
    let Some(remote_id) = remote_id else {
        return SyncState::Ahead;
    };
    if remote_id == local_id {
        SyncState::Synced
    } else if is_ancestor(repo, remote_id, local_id) {
        SyncState::Ahead
    } else if is_ancestor(repo, local_id, remote_id) {
        SyncState::Behind
    } else {
        SyncState::Diverged
    }
}
