//! Recheck the plan against GitHub and the refreshed local state as each step runs.

use super::*;

/// Run a confirmed land plan. The first failure stops execution — later
/// steps report as skipped. The merge step re-checks GitHub just-in-time
/// (never merge against stale facts), and every cleanup step adapts to the
/// refreshed snapshot: GitHub may have deleted the branch on merge, the
/// fetch may have pruned the bookmark, a merge-commit landing turns the
/// local changes into immutable trunk ancestry that must not be abandoned.
pub fn execute_land(
    plan: &LandPlan,
    vcs: &dyn LandVcs,
    forge: &dyn LandForge,
) -> Result<LandOutcome, ForgeError> {
    if !plan.blockers.is_empty() {
        return Err(ForgeError::Land(format!(
            "the plan has blockers: {}",
            plan.blockers
                .iter()
                .map(|b| b.message.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        )));
    }
    let mut steps: Vec<LandStep> = plan
        .actions
        .iter()
        .map(|action| LandStep {
            action: action.clone(),
            status: SubmitStepStatus::Skipped,
            detail: None,
        })
        .collect();
    let mut failed = false;
    for step in &mut steps {
        match run_land_step(&step.action, plan, vcs, forge) {
            Ok(detail) => {
                step.status = SubmitStepStatus::Done;
                step.detail = Some(detail);
            }
            Err(message) => {
                step.status = SubmitStepStatus::Failed;
                step.detail = Some(message);
                failed = true;
                break;
            }
        }
    }
    Ok(LandOutcome { steps, failed })
}

/// Point an open pull request at `to_base`, unless GitHub already did or
/// keeps that to itself: it moves the bases in its own stacks, and refuses
/// anyone else's retarget there.
fn retarget(
    number: u64,
    to_base: &str,
    trunk: &str,
    forge: &dyn LandForge,
) -> Result<String, String> {
    let land = forge
        .pr_land_state(number, trunk)
        .map_err(|err| err.to_string())?;
    if land.state != PrState::Open {
        return Ok(format!(
            "#{number} is no longer open; leaving its base alone"
        ));
    }
    if land.base_branch == to_base {
        return Ok(format!(
            "GitHub already retargeted #{number} onto {to_base}"
        ));
    }
    if land.stack.is_some() {
        return Ok(format!(
            "#{number} is in a GitHub stack; GitHub moves its base itself"
        ));
    }
    forge
        .update_pr_base(number, to_base)
        .map_err(|err| err.to_string())?;
    Ok(format!("Retargeted #{number} onto {to_base}"))
}

/// Point someone else's pull request at `to_base`, the trunk: its base
/// `from_base` has landed and is about to be deleted. Left as it is when
/// it is no longer open, when GitHub already moved it, when it is in a
/// GitHub stack, and when its base is no longer the one the plan saw: its
/// author pointed it somewhere else in the meantime, and that stands.
/// The answer says what the pull request shows from here on. Its branch
/// is not pushed to: it keeps the commits of `from_base` as they were
/// when it was built. `method` is the plan's merge method, when the plan
/// says.
#[allow(clippy::too_many_arguments)]
pub(super) fn retarget_other(
    number: u64,
    who: &str,
    branch: &str,
    from_base: &str,
    to_base: &str,
    trunk: &str,
    method: Option<MergeMethod>,
    forge: &dyn LandForge,
    vcs: &dyn LandVcs,
) -> Result<String, String> {
    let land = forge
        .pr_land_state(number, trunk)
        .map_err(|err| err.to_string())?;
    if land.state != PrState::Open {
        return Ok(format!("{who} is no longer open; its base was left alone"));
    }
    // Whether the branch landed with its own commits (a merge commit).
    // The plan's method says, when the plan merged it. A run that only
    // reconciles asks the repository: such a branch is trunk's history
    // after the fetch, its bookmark's commit settled or no longer drawn.
    // Everything else landed as other commits.
    //
    // With its own commits on trunk, nothing under their pull request is
    // replaced by this landing: it shows what it showed before. That is
    // only its own changes, unless something replaced commits under it
    // earlier (a published rewrite, or the rebase of an earlier round).
    let landed_as_it_is = match method {
        Some(method) => method == MergeMethod::Merge,
        None => vcs.snapshot().is_ok_and(|snapshot| {
            snapshot
                .bookmarks
                .iter()
                .find(|b| b.name == from_base && b.is_local)
                .is_some_and(|b| {
                    snapshot
                        .nodes
                        .iter()
                        .find(|n| n.id == b.target)
                        .is_none_or(GraphNode::is_settled)
                })
        }),
    };
    let shows = if landed_as_it_is {
        format!(
            "It shows what it showed before: \u{201c}{from_base}\u{201d} landed with its \
             own commits"
        )
    } else {
        format!(
            "It shows the landed commits its branch still carries as its own until its \
             author rebases \u{201c}{branch}\u{201d}"
        )
    };
    if land.base_branch == to_base {
        return Ok(format!("GitHub already pointed {who} at {to_base}. {shows}"));
    }
    if land.base_branch != from_base {
        return Ok(format!(
            "{who} targets \u{201c}{}\u{201d} now, not \u{201c}{from_base}\u{201d}: its base \
             was changed since this plan was made, and was left as it is",
            land.base_branch
        ));
    }
    if land.stack.is_some() {
        return Ok(format!(
            "{who} is in a GitHub stack; GitHub moves its base itself"
        ));
    }
    forge
        .update_pr_base(number, to_base)
        .map_err(|err| err.to_string())?;
    Ok(format!("Pointed {who} at {to_base}. {shows}"))
}

/// The merge method a plan lands with, when the plan says: the one that
/// was asked for, or else the one its own merge or hand-off step carries.
/// A plan that only reconciles, under the automatic method, does not say.
fn plan_method(plan: &LandPlan) -> Option<MergeMethod> {
    plan.options.method.or_else(|| {
        plan.actions.iter().find_map(|action| match action {
            LandAction::MergePr { method, .. }
            | LandAction::EnableAutoMerge { method, .. }
            | LandAction::EnqueuePr { method, .. } => Some(*method),
            _ => None,
        })
    })
}

/// The commits of `root` and of the stack's head, when `root` is below
/// the head on its first-parent line and is not the head itself: what a
/// rebase of `root` carries onto trunk that pull requests will land, and
/// more than one change of it. Nothing for a chain that is not the
/// stack's own (work started off to the side, or the working copy).
fn rest_of_stack(
    snapshot: &RepoSnapshot,
    head_bookmark: &str,
    root: &str,
) -> Option<(String, String)> {
    let head = snapshot
        .bookmarks
        .iter()
        .find(|b| b.name == head_bookmark && b.is_local)?;
    let top = snapshot.nodes.iter().find(|n| n.id == head.target)?;
    let mut at = top;
    while at.id != root {
        if at.is_settled() {
            return None;
        }
        let below = at.parents.first()?;
        at = snapshot.nodes.iter().find(|n| n.id == *below)?;
    }
    (at.id != top.id).then(|| (at.commit_id.clone(), top.commit_id.clone()))
}

/// Whether any change in the mutable history under `bookmark` carries a
/// conflict — the push gate's question, walked over the refreshed
/// snapshot from the bookmark's target down to the immutable base.
fn conflicted_under(snapshot: &RepoSnapshot, bookmark: &str) -> bool {
    let Some(state) = snapshot.bookmarks.iter().find(|b| b.name == bookmark) else {
        return false;
    };
    let by_id: std::collections::HashMap<&str, &GraphNode> =
        snapshot.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let mut queue: Vec<&str> = vec![state.target.as_str()];
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    while let Some(id) = queue.pop() {
        if !seen.insert(id) {
            continue;
        }
        let Some(node) = by_id.get(id) else { continue };
        if node.is_settled() {
            continue;
        }
        if node.has_conflict {
            return true;
        }
        queue.extend(node.parents.iter().map(String::as_str));
    }
    false
}

fn stale_head(number: u64) -> String {
    format!(
        "#{number}'s branch moved since this plan was made — review the fresh plan \
         and land again"
    )
}

fn stale_stack(number: u64) -> String {
    format!(
        "the GitHub stack around #{number} changed since this plan was made — review \
         the fresh plan and land again"
    )
}

fn stale_base(number: u64, base: &str, trunk: &str) -> String {
    format!(
        "#{number} now targets \u{201c}{base}\u{201d}, not \u{201c}{trunk}\u{201d} — review \
         the fresh plan and land again"
    )
}

/// Merge one pull request outside any GitHub stack, through the endpoint
/// that has always done it.
#[allow(clippy::too_many_arguments)]
fn merge_plain(
    forge: &dyn LandForge,
    number: u64,
    bookmark: &str,
    method: MergeMethod,
    expected_head: &str,
    commit_title: Option<&str>,
    commit_message: Option<&str>,
    trunk: &str,
) -> Result<String, String> {
    match forge.merge_pr(number, method, expected_head, commit_title, commit_message) {
        Ok(()) => Ok(format!("Merged #{number} ({bookmark}) into {trunk}")),
        Err(err) => {
            // GitHub occasionally errors on a merge that went through;
            // believe the PR over the error.
            if let Ok(after) = forge.pr_land_state(number, trunk) {
                if after.state == PrState::Merged {
                    return Ok(format!(
                        "Merged #{number} ({bookmark}) into {trunk} (GitHub reported an \
                         error, but the merge went through)"
                    ));
                }
            }
            Err(err.to_string())
        }
    }
}

/// Resolve the lease for a GitHub automation mutation. Candidate actions
/// carry the full head read at plan time. A chained auto-merge happens
/// after this same plan rewrites and pushes the next bookmark, so it
/// validates GitHub's fresh full oid against jj's resulting short commit
/// id and leases that oid in the mutation.
fn automation_head_lease(
    number: u64,
    bookmark: &str,
    planned: Option<&str>,
    changes: Option<&[String]>,
    land: &PrLandState,
    vcs: &dyn LandVcs,
) -> Result<String, String> {
    if let Some(expected) = planned {
        return (land.head_commit == expected)
            .then(|| expected.to_owned())
            .ok_or_else(|| stale_head(number));
    }

    let snapshot = vcs.snapshot().map_err(|err| err.to_string())?;
    let state = snapshot
        .bookmarks
        .iter()
        .find(|state| state.name == bookmark && state.is_local)
        .ok_or_else(|| {
            format!(
                "\u{201c}{bookmark}\u{201d} disappeared before auto-merge could be armed — \
                 review the fresh plan and land again"
            )
        })?;
    let node = snapshot
        .nodes
        .iter()
        .find(|node| node.id == state.target)
        .ok_or_else(|| {
            format!(
                "could not resolve \u{201c}{bookmark}\u{201d}'s pushed commit before arming \
                 auto-merge — review the fresh plan and land again"
            )
        })?;
    if node.commit_id.is_empty() || !land.head_commit.starts_with(&node.commit_id) {
        return Err(stale_head(number));
    }
    // The bookmark and GitHub agree. That is not yet the commit this plan
    // was made for: the run's own fetch can bring another one under the
    // same name, when someone pushed to the branch or replaced it while
    // the pull request below it merged, and the bookmark follows. So the
    // bookmark has to hold the changes the plan listed for it, those and
    // no others, down to trunk.
    if let Some(changes) = changes {
        let mut here: Vec<&GraphNode> = Vec::new();
        let mut at = Some(node);
        while let Some(n) = at.filter(|n| !n.is_settled()) {
            here.push(n);
            at = n
                .parents
                .first()
                .and_then(|id| snapshot.nodes.iter().find(|p| p.id == *id));
        }
        here.reverse();
        let same = here.len() == changes.len()
            && here
                .iter()
                .zip(changes)
                .all(|(n, id)| n.id == *id || n.change_id == *id);
        if !same {
            return Err(format!(
                "\u{201c}{bookmark}\u{201d} does not hold what this plan was made for any more: \
                 it has {} now, and the plan listed {}. The fetch can bring that, when the \
                 branch was pushed to or replaced on GitHub in the meantime. Auto-merge was \
                 not armed on #{number} \u{2014} review the fresh plan and land again",
                id_list(here.iter().map(|n| n.id.as_str())),
                id_list(changes.iter().map(String::as_str)),
            ));
        }
    }
    Ok(land.head_commit.clone())
}

/// "a1, a2", or "nothing".
fn id_list<'a>(ids: impl Iterator<Item = &'a str>) -> String {
    let ids: Vec<&str> = ids.collect();
    if ids.is_empty() {
        "nothing".to_owned()
    } else {
        ids.join(", ")
    }
}

/// One step; the answer is the step's plain-language detail, the error the
/// failure story.
fn run_land_step(
    action: &LandAction,
    plan: &LandPlan,
    vcs: &dyn LandVcs,
    forge: &dyn LandForge,
) -> Result<String, String> {
    let trunk = &plan.base_branch;
    match action {
        LandAction::MarkReadyPr { number, .. } => {
            let land = forge
                .pr_land_state(*number, trunk)
                .map_err(|err| err.to_string())?;
            match land.state {
                PrState::Merged => {
                    return Ok(format!(
                        "#{number} already merged on GitHub — run Land again to reconcile"
                    ))
                }
                PrState::Closed => {
                    return Err(format!(
                        "#{number} was closed on GitHub without merging — reopen it \
                         or publish again"
                    ))
                }
                PrState::Open => {}
            }
            if !land.is_draft {
                return Ok(format!("#{number} is already ready for review"));
            }
            forge
                .mark_ready(&land.node_id)
                .map_err(|err| err.to_string())?;
            Ok(format!("Marked #{number} ready for review"))
        }
        LandAction::MergePr {
            number,
            bookmark,
            method,
            expected_head,
            commit_title,
            commit_message,
            with,
            stack,
        } => {
            // Just-in-time re-check, jjpr's posture: never merge against
            // stale facts — judged by the same options the plan was.
            let land = forge
                .pr_land_state(*number, trunk)
                .map_err(|err| err.to_string())?;
            // With pull requests riding along, this one sits above them
            // in a GitHub stack and targets the branch below it.
            let base = with.last().map_or(trunk.as_str(), |below| below.bookmark.as_str());
            match classify_candidate(*number, &land, base, trunk, &plan.options) {
                Readiness::AlreadyMerged => Ok(format!(
                    "#{number} was already merged on GitHub; reconciling"
                )),
                Readiness::AutomationRunning(story) => Err(story),
                Readiness::WaitingOnAutomatable(reasons) => Err(format!(
                    "#{number} is no longer ready to merge: {}",
                    reasons.join("; ")
                )),
                Readiness::Blocked(blockers) => Err(format!(
                    "#{number} is no longer ready to merge: {}",
                    blockers
                        .iter()
                        .map(|b| b.message.as_str())
                        .collect::<Vec<_>>()
                        .join("; ")
                )),
                Readiness::Ready => {
                    if land.head_commit != *expected_head {
                        return Err(stale_head(*number));
                    }
                    // Which endpoint GitHub accepts, and what a merge
                    // takes with it, both hang on the stack. One that was
                    // linked, dissolved or rebuilt since planning is a
                    // different merge from the one that was confirmed.
                    let seat = land.stack.as_ref();
                    if seat.map(|seat| seat.number) != *stack
                        || seat.is_some_and(|seat| seat.base != *trunk)
                    {
                        return Err(stale_stack(*number));
                    }
                    let Some(seat) = seat else {
                        return merge_plain(
                            forge,
                            *number,
                            bookmark,
                            *method,
                            expected_head,
                            commit_title.as_deref(),
                            commit_message.as_deref(),
                            trunk,
                        );
                    };
                    // Everything below lands in the same request: each
                    // must still be the pull request the plan read.
                    let mut below_base = trunk.as_str();
                    for (offset, lower) in with.iter().enumerate() {
                        let fresh = forge
                            .pr_land_state(lower.number, trunk)
                            .map_err(|err| err.to_string())?;
                        // The seats run up to the one asked for.
                        let expected_seat =
                            seat.position.checked_sub((with.len() - offset) as u32);
                        if !fresh.stack.as_ref().is_some_and(|s| {
                            s.number == seat.number && Some(s.position) == expected_seat
                        }) {
                            return Err(stale_stack(lower.number));
                        }
                        if fresh.head_commit != lower.expected_head {
                            return Err(stale_head(lower.number));
                        }
                        match classify_candidate(
                            lower.number,
                            &fresh,
                            below_base,
                            trunk,
                            &plan.options,
                        ) {
                            Readiness::Ready => {}
                            _ => {
                                return Err(format!(
                                    "#{} is no longer ready to merge — review the fresh \
                                     plan and land again",
                                    lower.number
                                ))
                            }
                        }
                        below_base = lower.bookmark.as_str();
                    }
                    // One more look at the pull request asked for, as late
                    // as it can be. GitHub leases its head and nothing
                    // else: if the stack was dissolved since the first
                    // look, the request would merge it into the branch
                    // below. This narrows that to the time one request
                    // takes; GitHub offers nothing that closes it.
                    if !with.is_empty() {
                        let last = forge
                            .pr_land_state(*number, trunk)
                            .map_err(|err| err.to_string())?;
                        let same = last.state == PrState::Open
                            && last.head_commit == *expected_head
                            && last.base_branch == base
                            && last.stack.as_ref().is_some_and(|s| {
                                s.number == seat.number
                                    && s.position == seat.position
                                    && s.base == *trunk
                            });
                        if !same {
                            return Err(stale_stack(*number));
                        }
                    }
                    let together = number_list(
                        with.iter().map(|lower| lower.number).chain([*number]),
                    );
                    match forge.merge_stacked(
                        *number,
                        *method,
                        expected_head,
                        commit_title.as_deref(),
                        commit_message.as_deref(),
                        plan.options.bypass,
                    ) {
                        Ok(AsyncMerge::Merged { .. }) => Ok(format!(
                            "Merged {together} into {trunk} (GitHub stack {})",
                            seat.number
                        )),
                        // Nothing has merged: GitHub lands it from the
                        // queue, and the steps after this one are for a
                        // merge that happened.
                        Ok(AsyncMerge::Enqueued) => Err(format!(
                            "GitHub answered that #{number} is in \u{201c}{trunk}\u{201d}'s \
                             merge queue, so it has not merged yet — it lands from there; \
                             run Land again afterwards to reconcile"
                        )),
                        Err(err) => {
                            if let Ok(after) = forge.pr_land_state(*number, trunk) {
                                if after.state == PrState::Merged {
                                    return Ok(format!(
                                        "Merged {together} into {trunk} (GitHub reported \
                                         an error, but the merge went through)"
                                    ));
                                }
                            }
                            // GitHub declined the request, and with it every
                            // pull request below the one asked for.
                            if let ForgeError::MergeFailed { reason, .. } = &err {
                                if !with.is_empty() {
                                    return Err(format!(
                                        "GitHub did not merge {together}. Nothing was merged: \
                                         a GitHub stack merges all or none. GitHub's reason: \
                                         {reason}"
                                    ));
                                }
                            }
                            Err(err.to_string())
                        }
                    }
                }
            }
        }
        LandAction::AwaitRestack {
            number,
            from_head,
            merged_here,
            ..
        } => match forge
            .await_restack(*number, from_head)
            .map_err(|err| err.to_string())?
        {
            Restack::Rebased => Ok(format!(
                "GitHub rebased the rest of the stack onto {trunk}"
            )),
            Restack::Conflicting => Ok(format!(
                "GitHub cannot rebase #{number}: it conflicts with \u{201c}{trunk}\u{201d}. \
                 The rest of the stack is rebased here, where the conflict can be resolved"
            )),
            Restack::Unmoved if *merged_here => Err(format!(
                "GitHub has not rebased #{number} yet, and a rebase from here could cross \
                 its own — nothing was fetched, rebased or pushed; land again in a moment"
            )),
            Restack::Unmoved => Ok(format!(
                "GitHub has left #{number} as it was; the rest of the stack is rebased \
                 here instead"
            )),
        },
        LandAction::CheckLanded {
            number,
            bookmark,
            bottom_commit,
            top_commit,
        } => {
            let untouched = "nothing was rebased, pushed or cleaned up";
            let land = forge
                .pr_land_state(*number, trunk)
                .map_err(|err| err.to_string())?;
            if land.state != PrState::Merged {
                return Err(format!(
                    "#{number} does not read as merged on GitHub after all — {untouched}; \
                     land again"
                ));
            }
            let Some(landing) = land.merge_commit.as_deref() else {
                return Err(format!(
                    "GitHub reports #{number} merged without naming the commit, so \
                     there is nothing to check \u{201c}{trunk}\u{201d} against — {untouched}"
                ));
            };
            let short = &landing[..landing.len().min(8)];
            // Whether GitHub merged the commit that is here. A merge in a
            // GitHub stack leases only the head of the pull request asked
            // for, so a push to a lower one in that instant lands with it.
            let same_head = same_commit(&land.head_commit, top_commit);
            match vcs
                .landed(&plan.remote, trunk, landing, &land.head_commit, bottom_commit, top_commit)
                .map_err(|err| err.to_string())?
            {
                LandedCheck::Landed => Ok(format!(
                    "\u{201c}{trunk}\u{201d} holds everything under \u{201c}{bookmark}\u{201d} \
                     (#{number} landed as {short})"
                )),
                LandedCheck::Held if same_head => Ok(format!(
                    "\u{201c}{trunk}\u{201d} holds everything under \u{201c}{bookmark}\u{201d}: \
                     #{number}'s own merge {short} is not what put it there, the changes \
                     arrived another way"
                )),
                LandedCheck::Held => Ok(format!(
                    "\u{201c}{trunk}\u{201d} holds everything under \u{201c}{bookmark}\u{201d}. \
                     #{number} was merged from {}, not from {top_commit} as it is here, so \
                     its merge {short} may hold commits that were pushed from elsewhere",
                    &land.head_commit[..land.head_commit.len().min(top_commit.len().max(8))]
                )),
                LandedCheck::Unfetched => Err(format!(
                    "#{number} merged as {short}, but the fetch did not bring that \
                     commit — {untouched}; land again"
                )),
                LandedCheck::Elsewhere => Err(format!(
                    "{} ({untouched})",
                    merged_elsewhere(*number, bookmark, land.merged_into(), trunk)
                )),
                LandedCheck::Missing { paths, more } => {
                    // Commits trunk already has cannot be rebased onto it
                    // and published again: say what happened instead.
                    // (A leftover asked for by name has no changes
                    // listed; one under a stack is drawn, as history.)
                    let in_trunk = plan
                        .segments
                        .iter()
                        .any(|s| s.bookmark == *bookmark && s.change_ids.is_empty())
                        || vcs.snapshot().is_ok_and(|snapshot| {
                            snapshot.nodes.iter().any(|n| {
                                n.is_settled()
                                    && (same_commit(top_commit, &n.commit_id)
                                        || same_commit(&n.commit_id, top_commit))
                            })
                        });
                    Err(format!(
                        "{} ({untouched})",
                        if in_trunk {
                            kept_nothing(*number, bookmark, trunk, &paths, more)
                        } else {
                            missing_changes(*number, bookmark, trunk, same_head, &paths, more)
                        }
                    ))
                }
            }
        }
        LandAction::EnableAutoMerge {
            number,
            bookmark,
            method,
            expected_head,
            commit_title,
            commit_message,
        } => {
            let land = forge
                .pr_land_state(*number, trunk)
                .map_err(|err| err.to_string())?;
            if land.state == PrState::Merged {
                return Ok(format!(
                    "#{number} already merged on GitHub — run Land again to reconcile"
                ));
            }
            if land.auto_merge_enabled {
                return Ok(format!("auto-merge is already enabled on #{number}"));
            }
            if land.in_merge_queue {
                return Ok(format!("#{number} is already in the merge queue"));
            }
            if land.stack.is_some() {
                return Ok(format!(
                    "#{number} is in a GitHub stack now, which Jiji merges itself — run \
                     Land again when its checks pass"
                ));
            }
            if land.is_draft {
                return Ok(format!(
                    "#{number} is still a draft — auto-merge cannot arm until it is \
                     marked ready for review"
                ));
            }
            // Auto-merge merges into whatever the base is when the checks
            // pass. Arm it only on a pull request that points at trunk.
            if land.base_branch != *trunk {
                return Err(stale_base(*number, &land.base_branch, trunk));
            }
            // GitHub refuses to arm auto-merge on a PR it would merge
            // outright; skip politely — the next Land run merges it.
            if land.merge_state.merges_now() {
                return Ok(format!(
                    "#{number} is already ready to merge — run Land again to merge \
                     it directly"
                ));
            }
            let changes = plan
                .segments
                .iter()
                .find(|s| s.bookmark == *bookmark)
                .map(|s| s.change_ids.as_slice());
            let expected_head = automation_head_lease(
                *number,
                bookmark,
                expected_head.as_deref(),
                changes,
                &land,
                vcs,
            )?;
            forge
                .enable_auto_merge(
                    &land.node_id,
                    *method,
                    &expected_head,
                    commit_title.as_deref(),
                    commit_message.as_deref(),
                )
                .map_err(|err| err.to_string())?;
            Ok(format!(
                "Auto-merge enabled on #{number}; GitHub merges it once its \
                 requirements are met — run Land again afterwards to reconcile"
            ))
        }
        LandAction::EnqueuePr {
            number,
            method,
            expected_head,
            ..
        } => {
            let land = forge
                .pr_land_state(*number, trunk)
                .map_err(|err| err.to_string())?;
            if land.state == PrState::Merged {
                return Ok(format!(
                    "#{number} already merged on GitHub — run Land again to reconcile"
                ));
            }
            if land.in_merge_queue {
                return Ok(format!("#{number} is already in the merge queue"));
            }
            if land.queue_method != Some(*method) {
                return Err(format!(
                    "\u{201c}{trunk}\u{201d}'s merge-queue method changed since this \
                     plan was made — review the fresh plan and land again"
                ));
            }
            if land.head_commit != *expected_head {
                return Err(stale_head(*number));
            }
            // The queue asked about is trunk's. A pull request that
            // points elsewhere by now would join another branch's queue.
            if land.base_branch != *trunk {
                return Err(stale_base(*number, &land.base_branch, trunk));
            }
            if let Some(seat) = &land.stack {
                if seat.base != *trunk {
                    return Err(stale_stack(*number));
                }
                let answer = forge
                    .enqueue_stacked(*number, expected_head)
                    .map_err(|err| err.to_string())?;
                if matches!(answer, AsyncMerge::Merged { .. }) {
                    return Ok(format!(
                        "#{number} already merged on GitHub — run Land again to reconcile"
                    ));
                }
            } else {
                forge
                    .enqueue_pr(&land.node_id, expected_head)
                    .map_err(|err| err.to_string())?;
            }
            Ok(format!(
                "#{number} added to the merge queue — run Land again once it lands"
            ))
        }
        LandAction::FetchRemote { remote } => {
            vcs.git_fetch(remote).map_err(|err| err.to_string())
        }
        LandAction::RebaseOntoTrunk {
            root_change, off, ..
        } => {
            let snapshot = vcs.snapshot().map_err(|err| err.to_string())?;
            // The root by the id it answers to now. A change that
            // answers to its commit ids has more than one commit since
            // the plan was made: the fetch brought a second copy.
            let root_now: String;
            let root_change: &String = if snapshot.nodes.iter().any(|n| n.id == *root_change) {
                root_change
            } else {
                let copies: Vec<&GraphNode> = snapshot
                    .nodes
                    .iter()
                    .filter(|n| n.change_id == *root_change)
                    .collect();
                match copies.as_slice() {
                    [] => {
                        return Ok(format!(
                            "{root_change} is already gone — nothing left to rebase"
                        ))
                    }
                    // One commit of it is here, and every other is what
                    // someone else's branch keeps of an earlier version:
                    // the fetch brought their branch, built before this
                    // change was rewritten and published. Those copies
                    // are not the user's to abandon, and this one is the
                    // change. (The old copies stay in view for as long as
                    // their branch keeps them: nothing here moves it.)
                    [only] if !only.diverged_here() => {
                        root_now = only.id.clone();
                        &root_now
                    }
                    // GitHub rebased its own copy after a merge in its
                    // stack, while the one here had changes GitHub did
                    // not have.
                    _ => {
                        return Err(format!(
                            "{root_change} exists more than once here now ({}): the fetch \
                             brought a copy GitHub rebased, and the one here had changes \
                             GitHub did not have. Nothing was rebased or pushed — abandon the \
                             copy you do not want, point its bookmark at the other, and land \
                             again",
                            copies
                                .iter()
                                .map(|n| n.commit_id.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ))
                    }
                }
            };
            // This rebase replays what is left of the stack onto trunk
            // one change at a time, and the pull requests then land what
            // it made. That has to end where one merge of the stack's tip
            // would, the question the plan asks before a first merge. It
            // is asked again here, where the bottom of the stack has
            // landed already and the plan had nothing to ask it about,
            // and against trunk as the fetch just left it. A difference
            // stops the run before this part of the stack is rewritten,
            // and before anything is pushed. Not for the rebase method,
            // as in the plan: GitHub then replays every commit of the tip
            // too, and there is nothing for the two to differ in.
            let replayed_either_way = plan_method(plan) == Some(MergeMethod::Rebase);
            let rest = rest_of_stack(&snapshot, &plan.head_bookmark, root_change)
                .filter(|_| !replayed_either_way);
            if let Some((bottom, tip)) = rest {
                let check = vcs
                    .lands_as_tip(&plan.remote, trunk, &bottom, &bottom, &tip)
                    .map_err(|err| err.to_string())?;
                if let TipCheck::Differs { paths, more } = check {
                    return Err(format!(
                        "What is left of this stack would not end on \u{201c}{trunk}\u{201d} as \
                         its tip would in one go: rebased one change at a time, \
                         \u{201c}{trunk}\u{201d} would differ in {}. \u{201c}{trunk}\u{201d} changed \
                         there in a way that meets the stack's own changes. {root_change} and \
                         what is above it were not rebased, and nothing was pushed \u{2014} \
                         rebase {root_change} onto \u{201c}{trunk}\u{201d} yourself, look at \
                         what it does there, publish, and land again",
                        path_list(&paths, more)
                    ));
                }
            }
            // The backend names the destination itself and answers
            // plainly when the chain is already on it.
            vcs.rebase_onto_trunk(&plan.remote, trunk, root_change, off)
                .map_err(|err| err.to_string())
        }
        LandAction::PushStack { bookmarks } => {
            let snapshot = vcs.snapshot().map_err(|err| err.to_string())?;
            let live: Vec<String> = bookmarks
                .iter()
                .filter(|name| {
                    snapshot
                        .bookmarks
                        .iter()
                        .any(|b| b.name == **name && b.is_local && b.remote.is_some())
                })
                .cloned()
                .collect();
            if live.is_empty() {
                return Ok("nothing left to push".to_owned());
            }
            // The rebase records conflicts inside changes instead of
            // failing — and those markers must never reach the open PRs.
            // Stopping here leaves the cleanup steps skipped; resolving
            // and re-running Land plans the same reconcile again.
            let conflicted: Vec<&String> = live
                .iter()
                .filter(|name| conflicted_under(&snapshot, name))
                .collect();
            if !conflicted.is_empty() {
                return Err(format!(
                    "the rebase left conflicts under {} — resolve them locally, \
                     then run Land again to push and continue",
                    conflicted
                        .iter()
                        .map(|name| format!("\u{201c}{name}\u{201d}"))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            vcs.push_bookmarks(&live, &plan.remote).map_err(|err| {
                // The lease held: when the branch that had moved is one
                // that was taken over, its author pushed to it again.
                let refusal = err.to_string();
                match crate::takeover::pushed_to_again(
                    &refusal,
                    &snapshot.taken_over,
                    "publish, and land again",
                ) {
                    Some(story) => format!("{refusal}. {story}"),
                    None => refusal,
                }
            })
        }
        LandAction::RetargetPr {
            number, to_base, ..
        } => retarget(*number, to_base, trunk, forge),
        LandAction::RetargetOther {
            number,
            author,
            branch,
            from_base,
            to_base,
        } => {
            let who = jiji_core::snapshot::pr_by_author(*number, author.as_deref());
            // Someone else's pull request that cannot be pointed away is
            // not a reason to stop the landing half-way: the stack's own
            // steps go on, and the cleanup leaves the branch it is based
            // on in place (it asks GitHub before it deletes one).
            let method = plan_method(plan);
            Ok(retarget_other(
                *number, &who, branch, from_base, to_base, trunk, method, forge, vcs,
            )
            .unwrap_or_else(|err| {
                format!(
                    "{who} could not be pointed at {to_base} ({err}). \
                     \u{201c}{from_base}\u{201d} stays in place for it"
                )
            }))
        }
        LandAction::CleanupBookmark { bookmark, commit } => {
            let snapshot = vcs.snapshot().map_err(|err| err.to_string())?;
            let Some(state) = snapshot.bookmarks.iter().find(|b| b.name == *bookmark)
            else {
                return Ok(format!(
                    "\u{201c}{bookmark}\u{201d} is already gone — GitHub deleted it \
                     on merge and the fetch pruned it here"
                ));
            };
            let had_remote = state.remote.is_some();
            let was_local = state.is_local;
            // What landed is the commit the plan names. A bookmark that
            // points anywhere else was moved since, by an edit here or by
            // a push to its branch that the fetch brought: deleting it
            // would delete that, here and on the remote.
            //
            // The snapshot draws a bookmark's commit only while it is
            // outside trunk's history. One it does not draw (a segment a
            // merge commit landed) is left to the backend, which compares
            // inside the mutation either way.
            let at = snapshot
                .nodes
                .iter()
                .find(|n| n.id == state.target)
                .map_or("", |n| n.commit_id.as_str());
            // (Either id may be the longer one: the plan names a
            // snapshot's unique prefix, or the full id GitHub gave. This
            // look only words the answer; the backend's is exact.)
            let moved = !same_commit(at, commit) && !same_commit(commit, at);
            if !commit.is_empty() && !at.is_empty() && moved {
                // The usual reason: the branch got commits on GitHub that
                // were not here ("Update branch") before it was merged
                // there, and this run's fetch brought them. The bookmark
                // then sits on the commit GitHub merged, which the check
                // did not look at this time. The next Land plans from that
                // commit and cleans up.
                let merged_from = plan.actions.iter().find_map(|a| match a {
                    LandAction::CheckLanded {
                        number, bookmark: b, ..
                    } if b == bookmark => forge.pr_land_state(*number, trunk).ok().map(|l| (*number, l)),
                    _ => None,
                });
                if let Some((number, land)) = merged_from {
                    if same_commit(&land.head_commit, at) {
                        return Ok(format!(
                            "\u{201c}{bookmark}\u{201d} moved to {at} with the fetch: the commit \
                             #{number} was merged from on GitHub, which had more than was \
                             here. It was left in place this time, here and on {} — land \
                             again to clean it up",
                            plan.remote
                        ));
                    }
                }
                return Ok(format!(
                    "\u{201c}{bookmark}\u{201d} points at {at} now, not at {commit}, which is \
                     what landed — left in place, here and on {}; look at what it holds",
                    plan.remote
                ));
            }
            if had_remote {
                // GitHub closes every open pull request based on a branch
                // the moment the branch is deleted, merged or not (seen
                // on the sandbox). The plan pointed the ones it knew of
                // at trunk. Asked once more here, of GitHub and by base:
                // one opened since, one the batched list left out, or one
                // whose retarget did not go through must not be closed by
                // this cleanup.
                let based = forge.open_prs_based_on(bookmark).map_err(|err| {
                    format!(
                        "could not ask GitHub which pull requests are based on \
                         \u{201c}{bookmark}\u{201d} ({err}); nothing was deleted, here or on \
                         {} \u{2014} land again",
                        plan.remote
                    )
                })?;
                if !based.is_empty() {
                    // By author when it is someone else's: one whose
                    // branch is a bookmark here needs no name.
                    let listed: Vec<String> = based
                        .iter()
                        .map(|pr| {
                            let own = snapshot
                                .bookmarks
                                .iter()
                                .any(|b| b.is_local && b.name == pr.head_branch);
                            if own {
                                format!("#{}", pr.number)
                            } else {
                                pr.by_author()
                            }
                        })
                        .collect();
                    let (verb, them) = match listed.len() {
                        1 => ("is", "it"),
                        _ => ("are", "them"),
                    };
                    // In a GitHub stack only GitHub changes a base. It
                    // does after merging through the stack, sometimes a
                    // little late; it does not after a push that put the
                    // commits on trunk (seen on the sandbox), and then
                    // the pull request stays on this branch until the
                    // stack is dissolved.
                    let stacked = based.iter().any(|pr| {
                        pr.stack.is_some()
                            || forge
                                .pr_land_state(pr.number, trunk)
                                .is_ok_and(|land| land.stack.is_some())
                    });
                    let way_out = if stacked {
                        format!(
                            "In a GitHub stack only GitHub changes a base: land again in a \
                             moment, and if {them} {verb} still based on \
                             \u{201c}{bookmark}\u{201d} then, dissolve the stack (publish \
                             --no-stack) so that {them} can be pointed elsewhere"
                        )
                    } else {
                        format!("Point {them} at another branch, and land again to clean up")
                    };
                    return Ok(format!(
                        "\u{201c}{bookmark}\u{201d} was left in place, here and on {}: {} {verb} \
                         still based on it, and GitHub closes a pull request when its base \
                         branch is deleted. {way_out}",
                        plan.remote,
                        jiji_core::name_list(&listed)
                    ));
                }
            }
            if was_local {
                // The backend compares once more, inside the mutation.
                vcs.delete_bookmark_at(bookmark, if commit.is_empty() { at } else { commit })
                    .map_err(|err| format!("{err} (nothing was deleted on {})", plan.remote))?;
            }
            if had_remote {
                if let Err(err) = vcs.push_bookmarks(std::slice::from_ref(bookmark), &plan.remote) {
                    // Where the repository deletes the branch of a merged
                    // pull request by itself, GitHub does so a moment
                    // after the merge: after this run's fetch, every time
                    // it was tried on the sandbox. The push of the
                    // deletion is then refused, the branch not being
                    // where the fetch left it. A fetch tells whether that
                    // is all there is to it: with the branch gone from
                    // the remote, nothing is left to delete.
                    let gone = vcs.git_fetch(&plan.remote).is_ok()
                        && vcs.snapshot().is_ok_and(|after| {
                            !after
                                .bookmarks
                                .iter()
                                .any(|b| b.name == *bookmark && b.remote.is_some())
                        });
                    if !gone {
                        return Err(err.to_string());
                    }
                    return Ok(if was_local {
                        format!(
                            "Deleted \u{201c}{bookmark}\u{201d} here; GitHub had deleted its \
                             branch on {} already",
                            plan.remote
                        )
                    } else {
                        format!(
                            "\u{201c}{bookmark}\u{201d}'s branch on {} is gone already: GitHub \
                             deleted it",
                            plan.remote
                        )
                    });
                }
            }
            Ok(match (was_local, had_remote) {
                (true, true) => format!(
                    "Deleted \u{201c}{bookmark}\u{201d} here and on {}",
                    plan.remote
                ),
                (true, false) => format!("Deleted \u{201c}{bookmark}\u{201d}"),
                (false, _) => format!(
                    "Removed \u{201c}{bookmark}\u{201d}'s leftover branch on {}",
                    plan.remote
                ),
            })
        }
        LandAction::AbandonLanded {
            bookmark,
            change_ids,
            commits,
        } => {
            let snapshot = vcs.snapshot().map_err(|err| err.to_string())?;
            // Exactly the commits the landing check verified, and only
            // while they are still here and mutable. That is by commit
            // id on purpose. A change id names whatever the change has
            // become, so a change edited after the plan was made would be
            // abandoned with its new work. And a rebase merge lands
            // commits that keep jj's change ids, so after the fetch each
            // landed change exists twice, on trunk and here; the commit
            // id still names the one here.
            //
            // The ids handed on are the planned ones, not the snapshot's:
            // the backend resolves each to the one commit it names and
            // refuses an id that has become ambiguous.
            let planned = |n: &GraphNode| commits.iter().any(|c| same_commit(&n.commit_id, c));
            // The cleanup before this left the bookmark where it was (a
            // pull request is still based on its branch). Abandoning the
            // changes would delete the bookmark with them, and the next
            // push of deletions would delete the branch after all.
            let still_named = snapshot.bookmarks.iter().any(|b| {
                b.name == *bookmark
                    && b.is_local
                    && snapshot.nodes.iter().any(|n| n.id == b.target && planned(n))
            });
            if still_named {
                return Ok(format!(
                    "\u{201c}{bookmark}\u{201d} was left in place, and its changes with it"
                ));
            }
            let sweep: Vec<String> = commits
                .iter()
                .filter(|c| {
                    snapshot
                        .nodes
                        .iter()
                        .any(|n| !n.is_settled() && same_commit(&n.commit_id, c))
                })
                .cloned()
                .collect();
            // A planned change that is here under another commit was
            // edited since. It stays, and is named.
            let edited: Vec<&str> = change_ids
                .iter()
                .filter(|id| {
                    snapshot.nodes.iter().any(|n| {
                        (n.id == **id || n.change_id == **id)
                            && !n.is_settled()
                            && !planned(n)
                    })
                })
                .map(String::as_str)
                .collect();
            let kept = (!edited.is_empty()).then(|| {
                format!(
                    "{} changed here after this plan was made and was left in place",
                    edited.join(", ")
                )
            });
            if sweep.is_empty() {
                // Nothing of it is a change of this stack any more. That
                // is a landing that put these very commits on trunk (a
                // merge commit), or commits that are gone already (a
                // fetch that finds their branch deleted on the remote
                // takes them with it), or
                // commits someone else's branch still builds on, which
                // read as immutable here once their bookmark is deleted.
                // The last is not "part of trunk", and is said as it is.
                let resting = vcs.resting_on(commits).unwrap_or_default();
                if !resting.is_empty() && kept.is_none() {
                    return Ok(format!(
                        "\u{201c}{bookmark}\u{201d}'s landed changes stay in place: {} still \
                         {} on them",
                        jiji_core::name_list(&resting),
                        if resting.len() == 1 { "builds" } else { "build" },
                    ));
                }
                return Ok(kept.unwrap_or_else(|| {
                    format!(
                        "\u{201c}{bookmark}\u{201d}'s landed changes need no sweeping: they \
                         are part of trunk's history, or gone from here already"
                    )
                }));
            }
            // Whatever sits on these commits and is not one of them goes
            // onto trunk first. The plan moved the children it knew of. A
            // change started on a landed one since then (or one of the
            // planned changes, edited since) would be rebased by the
            // abandon onto what was below the landed commits: trunk as it
            // was before they landed. Its diff would survive and its tree
            // would lose everything that just landed.
            let late: Vec<String> = snapshot
                .nodes
                .iter()
                .filter(|n| {
                    !n.is_settled()
                        && !planned(n)
                        && n.parents.iter().any(|p| {
                            snapshot.nodes.iter().any(|parent| {
                                parent.id == *p
                                    && !parent.is_settled()
                                    && planned(parent)
                            })
                        })
                })
                .map(|n| n.id.clone())
                .collect();
            for child in &late {
                vcs.rebase_onto_trunk(&plan.remote, trunk, child, &sweep).map_err(|err| {
                    format!(
                        "{err} — {child} sits on \u{201c}{bookmark}\u{201d}'s landed changes \
                         and could not be moved onto \u{201c}{trunk}\u{201d}, so nothing was \
                         abandoned; land again to see what is left"
                    )
                })?;
            }
            // The backend refuses the whole set when one of the commits
            // was rewritten in the meantime (an edit in the working copy
            // is recorded as the mutation starts), and when a change that
            // is not in the set sits on it: one started after the look
            // above. Nothing is abandoned then, and its tree stays whole.
            let answer = vcs.abandon_changes(&sweep).map_err(|err| {
                // The landed bookmark is deleted before its changes are
                // swept. With it gone, no later Land finds these commits:
                // what is left is done by hand, and said so.
                let named = snapshot
                    .bookmarks
                    .iter()
                    .any(|b| b.name == *bookmark && b.is_local);
                if named {
                    format!(
                        "{err} — nothing under \u{201c}{bookmark}\u{201d} was abandoned; land \
                         again to see what is left"
                    )
                } else {
                    format!(
                        "{err} — nothing was abandoned. \u{201c}{bookmark}\u{201d} itself is \
                         cleaned up already, so Land will not come back for {}. What landed \
                         of them is on \u{201c}{trunk}\u{201d}: move anything that sits on \
                         them, or was added to them since, onto \u{201c}{trunk}\u{201d}, and \
                         abandon what is left",
                        change_ids.join(", ")
                    )
                }
            })?;
            // Someone else's branch still builds on the landed commits:
            // they stay as part of that branch's history, and that is the
            // whole story of this step.
            if answer.starts_with(jiji_core::backend::LANDED_LEFT_IN_PLACE) {
                return Ok(match kept {
                    Some(kept) => format!("{answer}; {kept}"),
                    None => answer,
                });
            }
            // Told by change id, as the plan listed them.
            let swept: Vec<&str> = change_ids
                .iter()
                .zip(commits)
                .filter(|(_, commit)| sweep.contains(commit))
                .map(|(change, _)| change.as_str())
                .collect();
            let mut story = format!("Abandoned {}", swept.join(", "));
            if !late.is_empty() {
                story.push_str(&format!(
                    "; {} sat on them and went onto \u{201c}{trunk}\u{201d} first",
                    late.join(", ")
                ));
            }
            Ok(match kept {
                Some(kept) => format!("{story}; {kept}"),
                None => story,
            })
        }
    }
}
