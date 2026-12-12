//! Turn the local stack and observed pull requests into a confirmable plan.

use super::*;
use crate::stacks::{stack_segments, RawSegment};

/// The squash commit's title and body: `PR title (#N)` — GitHub's own
/// squash-title convention — with the segment's change descriptions as
/// the body. A single change whose summary line repeats the PR title
/// contributes only its body, so nothing is said twice.
fn merge_message(
    method: MergeMethod,
    pr: &PrSummary,
    nodes: &[&GraphNode],
) -> (Option<String>, Option<String>) {
    if method != MergeMethod::Squash {
        return (None, None);
    }
    let title = format!("{} (#{})", pr.title.trim(), pr.number);
    let descriptions: Vec<&str> = nodes
        .iter()
        .map(|n| n.description.trim())
        .filter(|d| !d.is_empty())
        .collect();
    let message = match descriptions.as_slice() {
        [only] => {
            let (summary, body) = only.split_once('\n').unwrap_or((only, ""));
            if summary.trim() == pr.title.trim() {
                body.trim().to_owned()
            } else {
                (*only).to_owned()
            }
        }
        many => many.join("\n\n"),
    };
    (Some(title), Some(message))
}

/// One segment placed in the landing story, before DTO conversion.
struct PlacedSegment<'a> {
    raw_index: usize,
    bookmark: &'a str,
    change_ids: Vec<String>,
    pr: Option<PrSummary>,
    status: LandSegmentStatus,
    /// The segment's pull request's seat in a GitHub stack, merged or not.
    seat: Option<StackSeat>,
}

/// The commits a segment spans as the snapshot has them, bottom and top:
/// what a landing check is asked about. Commit ids, not change ids, so
/// the answer stays about exactly these changes whatever a fetch brings.
fn segment_span(raw: &RawSegment<'_>) -> (String, String) {
    let bottom = raw.nodes.first().expect("segments are never empty");
    let top = raw.nodes.last().expect("segments are never empty");
    (bottom.commit_id.clone(), top.commit_id.clone())
}

fn bookmark_synced(snapshot: &RepoSnapshot, name: &str) -> bool {
    snapshot
        .bookmarks
        .iter()
        .any(|b| b.name == name && b.sync == SyncState::Synced)
}

/// Whether the merge GitHub reports for a segment's branch is that
/// segment's landing, as far as this repository can tell right now.
/// `None` says it is, or that only a fetch can tell; the run's own
/// [`LandAction::CheckLanded`] settles it after fetching either way.
/// `Some` is the reason it certainly is not: a pull request merged into
/// another branch, or one whose merge does not hold what is here (an
/// earlier pull request under a reused branch name, or work added since).
#[allow(clippy::too_many_arguments)]
fn not_landed(
    number: u64,
    merge_commit: Option<&str>,
    head: &str,
    merged_into: &str,
    raw: &RawSegment<'_>,
    trunk: &str,
    remote: &str,
    vcs: &dyn LandVcs,
) -> Result<Option<String>, ForgeError> {
    let Some(landing) = merge_commit else {
        return Ok(None);
    };
    let (bottom, top) = segment_span(raw);
    let check = vcs
        .landed(remote, trunk, landing, head, &bottom, &top)
        .map_err(|err| ForgeError::Land(err.to_string()))?;
    // A segment that is trunk history already (see `landed_under`).
    let in_trunk = raw.nodes.iter().all(|n| n.is_settled());
    Ok(match check {
        LandedCheck::Landed | LandedCheck::Held | LandedCheck::Unfetched => None,
        // It merged into trunk, and trunk here does not have the commit:
        // trunk here is behind. The run fetches, then checks.
        LandedCheck::Elsewhere if merged_into == trunk => None,
        LandedCheck::Elsewhere => Some(merged_elsewhere(
            number,
            raw.bookmark,
            merged_into,
            trunk,
        )),
        LandedCheck::Missing { paths, more } if in_trunk => {
            Some(kept_nothing(number, raw.bookmark, trunk, &paths, more))
        }
        LandedCheck::Missing { paths, more } => Some(missing_changes(
            number,
            raw.bookmark,
            trunk,
            same_commit(head, &top),
            &paths,
            more,
        )),
    })
}

/// The bookmark `base` on the commit a stack sits on, when that commit is
/// trunk history and a pull request merged from exactly it: a segment
/// that landed with its own commits (a merge commit, or trunk moved onto
/// the branch), met again after a fetch made those commits immutable. The
/// walk from the head stops above it, so it is put back as a segment of
/// one: its landing still wants checking, its bookmark cleaning up, and
/// what sits on it rebasing. A run interrupted after such a merge, or an
/// auto-land job's next look, finds its way back through here.
///
/// `own` is the stack's bottom pull request and `base` the branch it
/// still targets. That is what makes the leftover this stack's business:
/// without it the pull request cannot land. A landed bookmark nothing
/// here is based on is left for `land` on that bookmark by name.
///
/// And it has to be this stack's alone. A branch other open pull requests
/// are based on is not a leftover of one stack: it may be a long-lived
/// branch (a `develop` merged into trunk with a merge commit looks exactly
/// like a landed segment), and removing it would move or close pull
/// requests that are none of this stack's business. Then nothing is done
/// about it, and the plan says what it always said: the bottom pull
/// request targets a branch that is not trunk.
fn landed_under<'a>(
    snapshot: &'a RepoSnapshot,
    prs: &RepoPrState,
    node: &'a GraphNode,
    own: u64,
    base: &str,
    forge: &dyn LandForge,
) -> Result<Option<RawSegment<'a>>, ForgeError> {
    if !node.is_settled() {
        return Ok(None);
    }
    let shared = prs.report.truncated
        || prs
            .report
            .prs
            .iter()
            .any(|pr| pr.base_branch == base && pr.number != own);
    if shared {
        return Ok(None);
    }
    let candidates = snapshot.bookmarks.iter().filter(|b| {
        b.name == base
            && b.is_local
            && !b.is_trunk
            && b.target == node.id
            && !prs.by_branch.contains_key(&b.name)
    });
    for bookmark in candidates {
        let merged = forge.find_merged_pr(&bookmark.name)?;
        if merged.is_some_and(|pr| same_commit(&pr.head_commit, &node.commit_id)) {
            return Ok(Some(RawSegment {
                bookmark: &bookmark.name,
                nodes: vec![node],
            }));
        }
    }
    Ok(None)
}

/// The plan for a head bookmark that has nothing mutable under it
/// because its pull request landed with its own commits: the same
/// leftover as [`landed_under`], asked for by name. There is no segment
/// to walk and often no commit drawn (the snapshot draws nothing inside
/// trunk's history that no mutable change sits on), so the plan goes by
/// the commit the pull request was merged from: check that it is part of
/// trunk and that trunk kept its content, then delete the bookmark, which
/// the backend does only while the bookmark points at exactly that commit.
///
/// That is all it does. It retargets nothing, and it does not run at all
/// while any open pull request is based on the branch: deleting a branch
/// on GitHub moves or closes the pull requests based on it, and a branch
/// with pull requests based on it may be a long-lived one that was merged
/// into trunk and goes on (see [`landed_under`]). A stack of the user's
/// own that still sits on it reconciles it through that stack's Land.
fn landed_head_plan(
    snapshot: &RepoSnapshot,
    prs: &RepoPrState,
    repo: &ForgeRepo,
    head_bookmark: &str,
    forge: &dyn LandForge,
    vcs: &dyn LandVcs,
    options: &LandOptions,
) -> Result<Option<LandPlan>, ForgeError> {
    let Some(bookmark) = snapshot
        .bookmarks
        .iter()
        .find(|b| b.name == head_bookmark && b.is_local && !b.is_trunk)
    else {
        return Ok(None);
    };
    if prs.by_branch.contains_key(head_bookmark) {
        return Ok(None);
    }
    let Some(merged) = forge.find_merged_pr(head_bookmark)? else {
        return Ok(None);
    };
    let Some(landing) = merged.merge_commit.as_deref() else {
        return Ok(None);
    };
    let head = merged.head_commit.as_str();
    // The bookmark has to sit on the commit that pull request was merged
    // from, as far as the snapshot can tell: on that very commit when it
    // is drawn, somewhere inside trunk's history when it is not. (The
    // delete at the end is exact either way, and nothing else is changed
    // on the strength of this look.)
    let on_head = match snapshot.nodes.iter().find(|n| n.id == bookmark.target) {
        Some(node) => node.is_settled() && same_commit(head, &node.commit_id),
        None => bookmark.is_merged,
    };
    if !on_head {
        return Ok(None);
    }
    let trunk = snapshot.trunk_bookmark.clone();
    let mut blockers = push_blockers(snapshot, repo);
    // And that commit has to be part of trunk here, content included. A
    // merge can take a branch in and keep none of its changes; GitHub
    // calls that merged too (seen on the sandbox). Then the bookmark is
    // all that still names the work, and it stays.
    // (The head stands for the whole pull request here: the backend asks
    // the merge about everything it brought in, not about one commit.)
    match vcs.landed(&repo.remote, &trunk, landing, head, head, head) {
        Ok(LandedCheck::Landed | LandedCheck::Held) => {}
        Ok(LandedCheck::Missing { paths, more }) => {
            blockers.push(LandBlocker::needs_user(kept_nothing(
                merged.number,
                head_bookmark,
                &trunk,
                &paths,
                more,
            )));
        }
        _ => return Ok(None),
    }
    let based_on_it: Vec<u64> = prs
        .report
        .prs
        .iter()
        .filter(|pr| pr.base_branch == head_bookmark)
        .map(|pr| pr.number)
        .collect();
    if !blockers.is_empty() {
        // Already not going to be deleted.
    } else if !based_on_it.is_empty() {
        blockers.push(LandBlocker::needs_user(format!(
            "\u{201c}{head_bookmark}\u{201d} landed (#{}), and {} still based on it. Jiji does \
             not delete a branch that open pull requests are based on: GitHub would move or \
             close them. If they are a stack of yours here, land that stack and it takes \
             \u{201c}{head_bookmark}\u{201d} with it; otherwise leave the branch",
            merged.number,
            match based_on_it.as_slice() {
                [one] => format!("#{one} is"),
                many => format!("{} are", number_list(many)),
            }
        )));
    } else if prs.report.truncated {
        blockers.push(LandBlocker::needs_user(format!(
            "\u{201c}{head_bookmark}\u{201d} landed (#{}), but the list of open pull requests is incomplete. \
             Jiji cannot tell whether one is based on it, and does not delete a branch that may have one",
            merged.number
        )));
    }
    let actions = if blockers.is_empty() {
        vec![
            LandAction::FetchRemote {
                remote: repo.remote.clone(),
            },
            LandAction::CheckLanded {
                number: merged.number,
                bookmark: head_bookmark.to_owned(),
                bottom_commit: head.to_owned(),
                top_commit: head.to_owned(),
            },
            LandAction::CleanupBookmark {
                bookmark: head_bookmark.to_owned(),
                commit: head.to_owned(),
            },
        ]
    } else {
        Vec::new()
    };
    Ok(Some(LandPlan {
        head_bookmark: head_bookmark.to_owned(),
        remote: repo.remote.clone(),
        base_branch: trunk,
        options: *options,
        segments: vec![LandSegment {
            bookmark: head_bookmark.to_owned(),
            change_ids: Vec::new(),
            pr: None,
            status: LandSegmentStatus::Merged {
                number: merged.number,
                url: merged.url.clone(),
            },
        }],
        actions,
        blockers,
        warnings: Vec::new(),
    }))
}

/// The first open pull request above `seat` in the same GitHub stack
/// whose bookmark here is not what GitHub has, told as the reason a merge
/// below it has to wait. GitHub rebases its own copy of every branch left
/// above a merge; a copy here that differs then exists twice (seen on the
/// sandbox: the change divergent, the bookmark conflicted, the push
/// refused).
fn unpublished_above(
    snapshot: &RepoSnapshot,
    prs: &RepoPrState,
    seat: &StackSeat,
) -> Option<String> {
    let mut above: Vec<&PrSummary> = prs
        .report
        .prs
        .iter()
        .filter(|pr| {
            pr.stack
                .as_ref()
                .is_some_and(|s| s.number == seat.number && s.position > seat.position)
        })
        .collect();
    above.sort_by_key(|pr| pr.stack.as_ref().map(|s| s.position));
    above
        .into_iter()
        .find(|pr| {
            prs.of_this_repository(pr)
                && snapshot.bookmarks.iter().any(|b| {
                    b.name == pr.head_branch && b.is_local && b.sync != SyncState::Synced
                })
        })
        .map(|pr| {
            format!(
                "\u{201c}{}\u{201d} (#{}) differs here from its branch on GitHub. It is in \
                 the same GitHub stack, and after a merge below it GitHub rebases its own \
                 copy of that branch — publish first, so there is one copy to rebase",
                pr.head_branch, pr.number
            )
        })
}

/// The pull requests above the candidate that land with it. In a GitHub
/// stack a merge takes everything below the pull request asked for, so a
/// round asks for the highest one that is ready: each next segment joins
/// while its pull request holds the next seat in the same stack, its
/// branch on GitHub is the commit here, and it reads ready (a draft
/// counts as ready; the plan promotes it). The first one that does not
/// ends the run and waits for a later round.
#[allow(clippy::too_many_arguments)]
fn stack_run(
    snapshot: &RepoSnapshot,
    raw_segments: &[RawSegment<'_>],
    placed: &[PlacedSegment<'_>],
    candidate: usize,
    seat: &StackSeat,
    trunk: &str,
    forge: &dyn LandForge,
    options: &LandOptions,
) -> Vec<(usize, PrSummary, PrLandState)> {
    let mut run: Vec<(usize, PrSummary, PrLandState)> = Vec::new();
    let mut base = raw_segments[candidate].bookmark;
    let above = placed.iter().filter(|p| p.raw_index > candidate);
    // Each next segment must hold the next seat up.
    for (p, next_seat) in above.zip(seat.position + 1..) {
        let Some(pr) = &p.pr else { break };
        // A failed read ends the run here; it never fails the plan.
        let Ok(fresh) = forge.pr_land_state(pr.number, trunk) else {
            break;
        };
        let seated = fresh
            .stack
            .as_ref()
            .is_some_and(|s| s.number == seat.number && s.position == next_seat);
        let raw = &raw_segments[p.raw_index];
        let (_, top) = segment_span(raw);
        if !seated
            || !bookmark_synced(snapshot, raw.bookmark)
            || !same_commit(&fresh.head_commit, &top)
            || raw.nodes.iter().any(|n| n.has_conflict)
        {
            break;
        }
        let mut promoted = fresh.clone();
        promoted.is_draft = false;
        if classify_candidate(pr.number, &promoted, base, trunk, options) != Readiness::Ready {
            break;
        }
        base = raw.bookmark;
        run.push((p.raw_index, pr.clone(), fresh));
    }
    run
}

// Status also reads this plan. A different GitHub project invalidates the
// whole read, while a push URL mismatch only prevents execution.
fn push_blockers(snapshot: &RepoSnapshot, repo: &ForgeRepo) -> Vec<LandBlocker> {
    match crate::remote::check_push(snapshot, &repo.remote) {
        Ok(()) => Vec::new(),
        Err(error) => vec![LandBlocker::needs_user(error.to_string())],
    }
}

/// Build the landing plan for the stack under `head_bookmark`.
///
/// Bottom-up, jjpr's walk: segments whose PR GitHub already merged are
/// recognized (the per-bookmark merged query — the batched open-PR state
/// cannot see merges) and get their reconcile planned; the first unmerged
/// segment is the landing candidate, evaluated against fresh per-PR state;
/// everything above waits for a later run. When a segment below the
/// candidate merged, this run is reconcile-only — the candidate's branch
/// still carries the merged segment's commits until the rebase and push go
/// through, so merging it in the same run would land a stale diff.
///
/// A merge GitHub reports counts only as far as the repository agrees
/// (`vcs`, see [`not_landed`]): one that certainly did not land this
/// segment leaves the segment unlanded, with the reason as a blocker.
pub fn plan_land(
    snapshot: &RepoSnapshot,
    prs: &RepoPrState,
    repo: &ForgeRepo,
    head_bookmark: &str,
    forge: &dyn LandForge,
    vcs: &dyn LandVcs,
    options: &LandOptions,
) -> Result<LandPlan, ForgeError> {
    repo.check_remote(snapshot)?;
    // A branch that was taken over has the pull request it was taken
    // over for, whatever else was opened from it since.
    let chosen = crate::takeover::for_plans(prs, snapshot, Some(&repo.remote));
    let prs: &RepoPrState = &chosen;
    let head = crate::SubmitHead::Bookmark { name: head_bookmark.to_owned() };
    let (mut raw_segments, mut warnings, below) = match stack_segments(snapshot, prs, &head) {
        Ok(found) => (found.named, found.warnings, found.parent),
        Err(message) => {
            // Nothing mutable under the head. It may be a landed
            // bookmark left on trunk's history.
            return landed_head_plan(snapshot, prs, repo, head_bookmark, forge, vcs, options)?
                .ok_or(ForgeError::Land(message));
        }
    };
    // A landed bookmark can also be what the stack sits on, with the
    // stack's bottom pull request still pointing at its branch.
    let still_based_on = raw_segments
        .first()
        .and_then(|raw| prs.by_branch.get(raw.bookmark))
        .map(|pr| (pr.number, pr.base_branch.clone()));
    if let (Some(below), Some((own, base))) = (below, still_based_on) {
        if let Some(raw) = landed_under(snapshot, prs, below, own, &base, forge)? {
            raw_segments.insert(0, raw);
        }
    }
    let trunk = snapshot.trunk_bookmark.clone();
    let mut blockers = push_blockers(snapshot, repo);
    if let Some(reason) = crate::stacks::pending_base(snapshot, below, &repo.remote) {
        blockers.push(LandBlocker::needs_user(reason));
    }
    if prs.report.truncated {
        warnings.push(
            "The list of open pull requests is incomplete. A stack PR may appear to be missing."
                .to_owned(),
        );
    }
    // Pull requests that rest on this stack and are someone else's: based
    // on one of its branches, with a branch that is no bookmark here.
    // They are never merged from here, and their branches never pushed
    // to. What a landing does to the branches under them is said for
    // each, by number and author, before anything runs.
    let own_branches: Vec<&str> = raw_segments.iter().map(|raw| raw.bookmark).collect();
    let others = crate::pr::others_on(snapshot, prs, &own_branches);
    // A pull request of this stack that was someone else's and was taken
    // over lands like any other of it. Named, so that the user sees whose
    // pull request a merge from here is.
    let taken: Vec<String> = raw_segments
        .iter()
        .filter_map(|raw| {
            let pr = prs.by_branch.get(raw.bookmark)?;
            crate::takeover::taken_over(snapshot, raw.bookmark, Some(pr), Some(&repo.remote))
        })
        .map(|entry| entry.by_author())
        .collect();
    if !taken.is_empty() {
        let one = taken.len() == 1;
        // The branch a landing below it rebases is pushed with the rest
        // of the stack, like every push from here with a lease on where
        // the last fetch saw it.
        let branches = if one { "its branch" } else { "their branches" };
        warnings.push(format!(
            "{} {} taken over, and {} with this stack like a pull request of your own: Land \
             rebases and pushes {branches} with the stack, merges {}, and removes {branches} \
             once {} landed",
            jiji_core::name_list(&taken),
            if one { "was" } else { "were" },
            if one { "lands" } else { "land" },
            if one { "it" } else { "them" },
            if one { "it has" } else { "they have" },
        ));
    }

    // Walk bottom-up: already-merged segments, then the landing candidate,
    // then the stacked rest.
    let mut placed: Vec<PlacedSegment> = Vec::new();
    let mut merged_top: Option<usize> = None;
    let mut candidate: Option<(usize, PrSummary, Option<PrLandState>)> = None;
    // The bottom-most segment with nothing to land through: no pull
    // request at all, or (with the reason) a merged one that did not land
    // it.
    let mut unpublished: Option<(&str, Option<String>)> = None;
    let mut bottom_resolved = true;
    for (index, raw) in raw_segments.iter().enumerate() {
        let change_ids: Vec<String> = raw.nodes.iter().map(|n| n.id.clone()).collect();
        let open_pr = prs.by_branch.get(raw.bookmark).cloned();
        if !bottom_resolved {
            placed.push(PlacedSegment {
                raw_index: index,
                bookmark: raw.bookmark,
                change_ids,
                seat: open_pr.as_ref().and_then(|pr| pr.stack.clone()),
                pr: open_pr,
                status: LandSegmentStatus::Stacked,
            });
            continue;
        }
        match open_pr {
            Some(pr) => {
                if merged_top.is_some() {
                    // Reconcile-only run: this PR stays put until the
                    // stack below it is rebased, pushed, and re-checked.
                    bottom_resolved = false;
                    candidate = Some((index, pr.clone(), None));
                    placed.push(PlacedSegment {
                        raw_index: index,
                        bookmark: raw.bookmark,
                        change_ids,
                        seat: pr.stack.clone(),
                        pr: Some(pr),
                        status: LandSegmentStatus::Stacked,
                    });
                    continue;
                }
                // The landing candidate: ask GitHub for fresh land state.
                let land = forge.pr_land_state(pr.number, &trunk)?;
                if land.state == PrState::Merged {
                    // Merged since the batched open-PR fetch — the
                    // recognition path catches the race.
                    let stray = not_landed(
                        pr.number,
                        land.merge_commit.as_deref(),
                        &land.head_commit,
                        land.merged_into(),
                        raw,
                        &trunk,
                        &repo.remote,
                        vcs,
                    )?;
                    if let Some(reason) = stray {
                        bottom_resolved = false;
                        unpublished = Some((raw.bookmark, Some(reason)));
                        placed.push(PlacedSegment {
                            raw_index: index,
                            bookmark: raw.bookmark,
                            change_ids,
                            pr: None,
                            status: LandSegmentStatus::Waiting,
                            seat: land.stack.clone(),
                        });
                        continue;
                    }
                    placed.push(PlacedSegment {
                        raw_index: index,
                        bookmark: raw.bookmark,
                        change_ids,
                        pr: None,
                        status: LandSegmentStatus::Merged {
                            number: pr.number,
                            url: pr.url.clone(),
                        },
                        seat: land.stack.clone(),
                    });
                    merged_top = Some(index);
                    continue;
                }
                bottom_resolved = false;
                placed.push(PlacedSegment {
                    raw_index: index,
                    bookmark: raw.bookmark,
                    change_ids,
                    seat: land.stack.clone(),
                    pr: Some(pr.clone()),
                    // Settled below once the candidate is classified.
                    status: LandSegmentStatus::Waiting,
                });
                candidate = Some((index, pr, Some(land)));
            }
            None => {
                let merged = forge.find_merged_pr(raw.bookmark)?;
                let stray = match &merged {
                    Some(merged) => not_landed(
                        merged.number,
                        merged.merge_commit.as_deref(),
                        &merged.head_commit,
                        merged.merged_into(),
                        raw,
                        &trunk,
                        &repo.remote,
                        vcs,
                    )?,
                    None => None,
                };
                match (merged, stray) {
                    (Some(merged), None) => {
                        placed.push(PlacedSegment {
                            raw_index: index,
                            bookmark: raw.bookmark,
                            change_ids,
                            pr: None,
                            status: LandSegmentStatus::Merged {
                                number: merged.number,
                                url: merged.url.clone(),
                            },
                            seat: merged.stack.clone(),
                        });
                        merged_top = Some(index);
                    }
                    (_, stray) => {
                        unpublished = Some((raw.bookmark, stray));
                        bottom_resolved = false;
                        placed.push(PlacedSegment {
                            raw_index: index,
                            bookmark: raw.bookmark,
                            change_ids,
                            pr: None,
                            status: LandSegmentStatus::Waiting,
                            seat: None,
                        });
                    }
                }
            }
        }
    }

    // A change that is here twice does not land in either form. What
    // would merge is whichever copy this stack happens to hold, an
    // earlier one as readily as the current: their branch, made a
    // bookmark here while it still carried an earlier copy of a change of
    // the user's, holds that earlier copy (seen on the sandbox: a landing
    // through it planned to merge around the user's own branch). Publish
    // refuses to push such a change; a branch that is in sync all the
    // same must not land it.
    //
    // This is about what the run would merge, or rebase and push: not
    // about a segment that has landed. A rebase merge keeps jj's change
    // ids, so once a fetch has brought trunk's commits, the copies here
    // of a change that landed that way read as divergent beside them
    // (the merge made by hand on GitHub, or by the auto-merge an earlier
    // landing armed). Those copies are what this run abandons.
    let still_to_land = placed
        .iter()
        .filter(|placed| !matches!(placed.status, LandSegmentStatus::Merged { .. }));
    for placed in still_to_land {
        let raw = &raw_segments[placed.raw_index];
        for node in raw.nodes.iter().filter(|node| node.diverged_here()) {
            let hint = crate::takeover::came_back_with(snapshot)
                .map(|hint| format!(". {hint}"))
                .unwrap_or_default();
            blockers.push(LandBlocker::needs_user(format!(
                "{} under \u{201c}{}\u{201d} is divergent: that change is here twice, and \
                 a landing would merge the copy this stack holds, which may be the earlier \
                 one. Resolve the divergence first{hint}",
                node.id, raw.bookmark
            )));
        }
    }

    let mut actions: Vec<LandAction> = Vec::new();
    if merged_top.is_some() {
        // Reconcile-only run. A segment above the merged set with nothing
        // to land through does not block the reconcile itself — publishing
        // continues afterwards.
        if let Some((bookmark, stray)) = &unpublished {
            warnings.push(stray.clone().unwrap_or_else(|| {
                format!(
                    "\u{201c}{bookmark}\u{201d} has no pull request yet — publish the \
                     stack once this reconcile lands"
                )
            }));
            if let Some(p) = placed.iter_mut().find(|p| p.bookmark == *bookmark) {
                p.status = LandSegmentStatus::Stacked;
            }
        }
        let landed: Vec<(usize, u64)> = placed
            .iter()
            .filter_map(|p| match p.status {
                LandSegmentStatus::Merged { number, .. } => Some((p.raw_index, number)),
                _ => None,
            })
            .collect();
        // The next PR up (the candidate this run leaves stacked) can arm
        // auto-merge once the reconcile has rebased and retargeted it —
        // GitHub then lands it as its fresh checks pass. Asked against
        // fresh land state so a repo without auto-merge, a queue-protected
        // trunk, a draft, or a pull request in a GitHub stack (which Jiji
        // merges itself) skips the hand-off; a failed lookup just means no
        // chain, never a failed plan.
        let chain_method = match (&candidate, options.bypass) {
            (Some((_, pr, None)), false) => forge
                .pr_land_state(pr.number, &trunk)
                .ok()
                .filter(|next| {
                    next.state == PrState::Open
                        && !next.is_draft
                        && !next.auto_merge_enabled
                        && !next.in_merge_queue
                        && next.auto_merge_allowed
                        && !next.queue_on_base
                        && next.stack.is_none()
                })
                .and_then(|next| pick_method(&next, options.method)),
            _ => None,
        };
        actions.extend(reconcile_actions(
            snapshot,
            prs,
            repo,
            &raw_segments,
            &placed,
            &landed,
            &others,
            &trunk,
            None,
            chain_method,
            &mut warnings,
            &mut blockers,
        ));
    } else if let Some((bookmark, stray)) = unpublished {
        blockers.push(LandBlocker::needs_user(stray.unwrap_or_else(|| {
            format!("\u{201c}{bookmark}\u{201d} has no pull request — publish the stack first")
        })));
    } else if let Some((index, pr, Some(land))) = &candidate {
        // Merge run: nothing below is pending — evaluate the candidate.
        let raw = &raw_segments[*index];
        let (_, top_commit) = segment_span(raw);
        let all_empty = raw.nodes.iter().all(|n| n.is_empty);
        if !bookmark_synced(snapshot, raw.bookmark)
            && all_empty
            && raw.nodes.iter().any(|n| n.parent_count > 1)
        {
            // A merge that went cleanly is empty too, and Publish skips
            // it by the same rule, so "publish first" would go back and
            // forth here as well. But the merge is how trunk came into
            // the branch, on top of commits the pull request holds: there
            // is nothing to close or abandon. It reaches the branch by a
            // push of the bookmark itself, once that push would drop
            // nothing the remote's branch holds.
            let how = match remote_holding_unmerged(snapshot, raw.bookmark) {
                Some(remote) => format!(
                    "{remote} has commits \u{201c}{0}\u{201d} lacks, which a push would drop \
                     from #{1}'s branch: merge {remote} in, push \u{201c}{0}\u{201d} from \
                     Bookmarks, then land",
                    raw.bookmark, pr.number
                ),
                None => format!(
                    "Push \u{201c}{0}\u{201d} from Bookmarks (jj git push -b {0}) to put the \
                     merge on #{1}'s branch, then land",
                    raw.bookmark, pr.number
                ),
            };
            blockers.push(LandBlocker::needs_user(format!(
                "\u{201c}{}\u{201d} and its GitHub branch differ, and Publish does not push \
                 the merge under it, which changes nothing itself. {how}",
                raw.bookmark
            )));
        } else if !bookmark_synced(snapshot, raw.bookmark) && all_empty {
            // Publish does not push a segment whose changes are all
            // empty, so "publish first" would send the two commands back
            // and forth. A rebase makes a change empty when trunk already
            // has what it did.
            blockers.push(LandBlocker::needs_user(format!(
                "every change under \u{201c}{}\u{201d} is empty here, so nothing is left to \
                 land through #{}, and Publish does not push an empty segment. Close #{} \
                 and abandon the change, or give it content; then publish, and land the \
                 rest",
                raw.bookmark, pr.number, pr.number
            )));
        } else if !bookmark_synced(snapshot, raw.bookmark) {
            blockers.push(LandBlocker::needs_user(format!(
                "\u{201c}{}\u{201d} and its GitHub branch differ — publish the stack \
                 first, so what merges is what you see here",
                raw.bookmark
            )));
        } else if !same_commit(&land.head_commit, &top_commit) {
            // The bookmark reads in sync against the last fetch, yet
            // GitHub's branch is somewhere else: it moved since.
            blockers.push(LandBlocker::behind_remote(format!(
                "#{}'s branch on GitHub is at {}, not at {top_commit} where \
                 \u{201c}{}\u{201d} is here — something pushed to it; fetch and look at \
                 what arrived before landing",
                pr.number,
                &land.head_commit[..land.head_commit.len().min(top_commit.len().max(8))],
                raw.bookmark
            )));
        }
        // A change with a jj conflict has the conflict's sides in its Git
        // tree, as files. jj does not push one, but a branch pushed some
        // other way can hold one, in sync and with a ready pull request;
        // GitHub sees ordinary files and would merge them.
        if let Some(node) = raw.nodes.iter().find(|n| n.has_conflict) {
            blockers.push(LandBlocker::needs_user(format!(
                "{} under \u{201c}{}\u{201d} has conflicts — resolve them and publish before \
                 landing; merged as it is, the conflict itself would land on \
                 \u{201c}{trunk}\u{201d} as files",
                node.id, raw.bookmark
            )));
        }
        // A GitHub stack lands on its own base, and a merge takes every
        // open pull request below the one asked for. A stack that lands
        // somewhere else would take this pull request there, along with
        // pull requests this plan never looked at.
        if let Some(seat) = land.stack.as_ref().filter(|seat| seat.base != trunk) {
            blockers.push(LandBlocker::needs_user(format!(
                "#{} is part of GitHub stack {}, which lands on \u{201c}{}\u{201d}, not on \
                 \u{201c}{trunk}\u{201d} — a merge would take it there; take it out of that \
                 stack on GitHub first",
                pr.number, seat.number, seat.base
            )));
        }
        // A merge queue owns the method; enqueuePullRequest has no method
        // input. Follow that configuration by default, and refuse an
        // explicitly different request instead of silently changing the
        // landing semantics the user selected.
        let queue_driven = land.queue_on_base && !options.bypass;
        let method = if queue_driven {
            match land.queue_method {
                Some(queue_method) => {
                    if let Some(requested) = options.method {
                        if requested != queue_method {
                            blockers.push(LandBlocker::needs_user(format!(
                                "\u{201c}{trunk}\u{201d}'s merge queue uses {} merges, \
                                 not the requested {} method — choose Auto or change \
                                 the queue configuration",
                                queue_method.label(),
                                requested.label()
                            )));
                        }
                    }
                    Some(queue_method)
                }
                None => {
                    blockers.push(LandBlocker::transient(format!(
                        "GitHub did not report \u{201c}{trunk}\u{201d}'s merge-queue \
                         method — plan again before enqueueing"
                    )));
                    None
                }
            }
        } else {
            pick_method(land, options.method)
        };
        if method.is_none() && !queue_driven {
            blockers.push(LandBlocker::needs_user(match options.method {
                Some(requested) => format!(
                    "{}/{} does not allow {} merges — pick another method",
                    repo.owner,
                    repo.name,
                    requested.label()
                ),
                None => format!(
                    "{}/{} allows none of GitHub's merge methods — check the \
                     repository's merge settings",
                    repo.owner, repo.name
                ),
            }));
        }
        // A draft lands too: the plan marks it ready for review as its own
        // confirmable step instead of sending the user to GitHub, and the
        // candidate is judged as if already promoted.
        let promote = land.is_draft;
        let effective = if promote {
            let mut promoted = land.clone();
            promoted.is_draft = false;
            promoted
        } else {
            land.clone()
        };
        let readiness = classify_candidate(pr.number, &effective, &trunk, &trunk, options);
        match &readiness {
            Readiness::AlreadyMerged => unreachable!("handled during the walk"),
            Readiness::Blocked(reasons) => blockers.extend(reasons.iter().cloned()),
            Readiness::AutomationRunning(story) => warnings.push(story.clone()),
            Readiness::Ready | Readiness::WaitingOnAutomatable(_) => {
                // The pull requests that ride along in the same request
                // are in sync by construction; the first one that is not
                // ends the run and is the one named here.
                let stranded = land
                    .stack
                    .as_ref()
                    .filter(|_| blockers.is_empty())
                    .and_then(|seat| unpublished_above(snapshot, prs, seat));
                if let Some(reason) = stranded {
                    blockers.push(LandBlocker::needs_user(reason));
                }
            }
        }
        // What follows starts landing a stack that has more above this
        // pull request, one pull request at a time. That has to end where
        // one merge of the stack's tip would. It always does while trunk
        // is where the stack was based, and nearly always when trunk has
        // moved. It does not when trunk made a change that a lower pull
        // request makes too and a higher one changes again: the tip as a
        // whole leaves trunk's version alone, and the pull requests in
        // turn replace it (seen on GitHub). So both results are worked
        // out before the first merge, against trunk as the last fetch
        // left it, and a difference stops the plan. GitHub's rebase
        // method replays every commit either way, so there is nothing to
        // compare for it.
        let more_above = raw_segments.len() > *index + 1;
        let starts_landing = matches!(
            readiness,
            Readiness::Ready | Readiness::WaitingOnAutomatable(_)
        );
        if blockers.is_empty()
            && more_above
            && starts_landing
            && method.is_some_and(|m| m != MergeMethod::Rebase)
        {
            let (bottom, first_top) = segment_span(raw);
            let (_, tip) = segment_span(raw_segments.last().expect("the candidate is one of them"));
            match vcs
                .lands_as_tip(&repo.remote, &trunk, &bottom, &first_top, &tip)
                .map_err(|err| ForgeError::Land(err.to_string()))?
            {
                TipCheck::Differs { paths, more } => {
                    blockers.push(LandBlocker::needs_user(format!(
                        "Landing this stack one pull request at a time would not end where \
                         landing its tip in one go would: \u{201c}{trunk}\u{201d} would differ \
                         in {}. \u{201c}{trunk}\u{201d} changed there after the stack was based, \
                         in a way that meets the stack's own changes. Rebase the stack onto \
                         \u{201c}{trunk}\u{201d} and publish first; the pull requests then show \
                         exactly what lands",
                        path_list(&paths, more)
                    )));
                }
                TipCheck::Same | TipCheck::Unknown => {}
            }
        }
        // Every segment this run merges: the candidate, and in a GitHub
        // stack whatever lands with it.
        let mut landing: Vec<usize> = Vec::new();
        if blockers.is_empty() {
            let method = method.expect("a missing method is a blocker");
            if land.checks == ChecksRollup::Failing && land.merge_state.merges_now() {
                warnings.push(format!(
                    "#{} has failing checks GitHub does not require for merging — \
                     landing proceeds past them",
                    pr.number
                ));
            }
            if options.bypass {
                let mut past: Vec<&str> = Vec::new();
                if effective.review == ReviewDecision::ChangesRequested {
                    past.push("requested changes");
                }
                if effective.review == ReviewDecision::ReviewRequired {
                    past.push("the required review");
                }
                if effective.checks == ChecksRollup::Failing
                    && !effective.merge_state.merges_now()
                {
                    past.push("failing checks");
                }
                if effective.checks == ChecksRollup::Pending {
                    past.push("running checks");
                }
                if land.queue_on_base {
                    past.push("the merge queue");
                }
                if !past.is_empty() {
                    warnings.push(format!(
                        "Bypassing {} on #{} — GitHub refuses the merge unless you \
                         may bypass this repository's protections",
                        past.join(", "),
                        pr.number
                    ));
                }
            }
            let mark_ready = LandAction::MarkReadyPr {
                number: pr.number,
                bookmark: raw.bookmark.to_owned(),
            };
            match &readiness {
                Readiness::Ready | Readiness::WaitingOnAutomatable(_)
                    if land.queue_on_base && !options.bypass =>
                {
                    // A queue-protected trunk: enqueue and let GitHub
                    // drive, whatever the readiness.
                    if promote {
                        actions.push(mark_ready);
                    }
                    actions.push(LandAction::EnqueuePr {
                        number: pr.number,
                        bookmark: raw.bookmark.to_owned(),
                        method,
                        expected_head: land.head_commit.clone(),
                    });
                    warnings.push(format!(
                        "\u{201c}{trunk}\u{201d} is protected by a merge queue; GitHub \
                         lands #{} with its configured {} method — run Land again \
                         afterwards to reconcile",
                        pr.number,
                        method.label()
                    ));
                    landing.push(*index);
                }
                Readiness::Ready => {
                    // In a GitHub stack, everything ready above the
                    // candidate lands in the same request. Bypass is the
                    // exception: GitHub allows it for the bottom pull
                    // request alone.
                    let run = match &land.stack {
                        Some(seat) if !options.bypass => stack_run(
                            snapshot,
                            &raw_segments,
                            &placed,
                            *index,
                            seat,
                            &trunk,
                            forge,
                            options,
                        ),
                        _ => Vec::new(),
                    };
                    if promote {
                        actions.push(mark_ready);
                    }
                    for (_, run_pr, run_land) in &run {
                        if run_land.is_draft {
                            actions.push(LandAction::MarkReadyPr {
                                number: run_pr.number,
                                bookmark: run_pr.head_branch.clone(),
                            });
                        }
                    }
                    // The pull request the merge asks for is the top of
                    // the run; the rest ride along, bottom first.
                    let mut members: Vec<(usize, &PrSummary, &PrLandState)> =
                        vec![(*index, pr, land)];
                    members.extend(run.iter().map(|(i, p, l)| (*i, p, l)));
                    let (top_index, top_pr, top_land) =
                        *members.last().expect("the candidate is always a member");
                    let with: Vec<LandsWith> = members[..members.len() - 1]
                        .iter()
                        .map(|(_, p, l)| LandsWith {
                            number: p.number,
                            bookmark: p.head_branch.clone(),
                            expected_head: l.head_commit.clone(),
                        })
                        .collect();
                    if !with.is_empty() && method == MergeMethod::Squash {
                        warnings.push(format!(
                            "GitHub lands {} in one request and writes the squash \
                             commits below #{} itself, from each pull request's title \
                             and commits",
                            number_list(members.iter().map(|(_, p, _)| p.number)),
                            top_pr.number
                        ));
                    }
                    let (commit_title, commit_message) =
                        merge_message(method, top_pr, &raw_segments[top_index].nodes);
                    actions.push(LandAction::MergePr {
                        number: top_pr.number,
                        bookmark: top_pr.head_branch.clone(),
                        method,
                        expected_head: top_land.head_commit.clone(),
                        commit_title,
                        commit_message,
                        with,
                        stack: land.stack.as_ref().map(|seat| seat.number),
                    });
                    landing.extend(members.iter().map(|(i, _, _)| *i));
                    // The next PR up can arm auto-merge once this merge's
                    // reconcile has rebased and retargeted it.
                    let chain_method = (!options.bypass
                        && land.auto_merge_allowed
                        && !land.queue_on_base)
                        .then_some(method);
                    let landed: Vec<(usize, u64)> =
                        members.iter().map(|(i, p, _)| (*i, p.number)).collect();
                    actions.extend(reconcile_actions(
                        snapshot,
                        prs,
                        repo,
                        &raw_segments,
                        &placed,
                        &landed,
                        &others,
                        &trunk,
                        Some(method),
                        chain_method,
                        &mut warnings,
                        &mut blockers,
                    ));
                }
                // `land` and `watch` both show this: `watch` sits through
                // the wait, and `land` itself says to land again.
                Readiness::WaitingOnAutomatable(waits) if land.stack.is_some() => {
                    blockers.extend(waits.iter().map(|wait| {
                        LandBlocker::transient(format!(
                            "{wait} — Jiji merges a GitHub stack itself when it settles"
                        ))
                    }));
                }
                Readiness::WaitingOnAutomatable(waits) => {
                    if land.auto_merge_allowed {
                        if promote {
                            actions.push(mark_ready);
                        }
                        let (commit_title, commit_message) = merge_message(method, pr, &raw.nodes);
                        actions.push(LandAction::EnableAutoMerge {
                            number: pr.number,
                            bookmark: raw.bookmark.to_owned(),
                            method,
                            expected_head: Some(land.head_commit.clone()),
                            commit_title,
                            commit_message,
                        });
                        warnings.push(format!(
                            "{} — auto-merge hands the wait to GitHub",
                            waits.join("; ")
                        ));
                        landing.push(*index);
                    } else {
                        blockers.extend(waits.iter().map(|wait| {
                            LandBlocker::transient(format!(
                                "{wait} — this repository has auto-merge disabled, \
                                 so Jiji merges it itself when it settles"
                            ))
                        }));
                    }
                }
                _ => {}
            }
        }
        for p in placed.iter_mut() {
            if blockers.is_empty() && (landing.contains(&p.raw_index) || p.raw_index == *index) {
                p.status = LandSegmentStatus::Landing;
            }
        }
    }

    let segments: Vec<LandSegment> = placed
        .into_iter()
        .map(|p| LandSegment {
            bookmark: p.bookmark.to_owned(),
            change_ids: p.change_ids,
            pr: p.pr,
            status: p.status,
        })
        .collect();

    Ok(LandPlan {
        head_bookmark: head_bookmark.to_owned(),
        remote: repo.remote.clone(),
        base_branch: trunk,
        options: *options,
        segments,
        actions,
        blockers,
        warnings,
    })
}

/// The reconcile tail shared by both plan flavors: fetch, check that
/// trunk really holds each landed segment, retarget the next PR, rebase
/// whatever still sits on the landed segments onto the new trunk, push
/// the rebased live bookmarks, then clean up each landed segment's
/// bookmark and changes. `landed` holds the landed segments' raw indices
/// with their pull request numbers, bottom first; `merge_method` is known
/// when this run performs the merge — a merge-commit landing skips the
/// abandon, since the local changes become trunk ancestry — and `None`
/// for GitHub-side merges, where the executor decides from the refreshed
/// snapshot. A `chain_method` arms auto-merge on the next PR as the run's
/// coda, so GitHub lands it once its rebased checks pass.
///
/// The check comes straight after the fetch and before everything else:
/// a merge that did not put the segment's changes on trunk must stop the
/// run while nothing here has been rebased, pushed, deleted or abandoned
/// on its account. The retarget comes next, ahead of the rebase and
/// push, so the next PR points at trunk for as short a time as possible
/// after its old base landed; merged there, it would land in a branch
/// nobody keeps.
#[allow(clippy::too_many_arguments)]
fn reconcile_actions(
    snapshot: &RepoSnapshot,
    prs: &RepoPrState,
    repo: &ForgeRepo,
    raw_segments: &[RawSegment<'_>],
    placed: &[PlacedSegment<'_>],
    landed: &[(usize, u64)],
    others: &[&PrSummary],
    trunk: &str,
    merge_method: Option<MergeMethod>,
    chain_method: Option<MergeMethod>,
    warnings: &mut Vec<String>,
    blockers: &mut Vec<LandBlocker>,
) -> Vec<LandAction> {
    let mut actions: Vec<LandAction> = Vec::new();
    let top = landed
        .iter()
        .map(|(index, _)| *index)
        .max()
        .expect("landed is never empty");

    // In a GitHub stack, GitHub rebases what is left above a merge and
    // pushes those branches itself, a moment after reporting the merge.
    // The rebase and push planned below would race it. So when the
    // lowest pull request left in the stack has a bookmark here (whether
    // or not this plan reaches that far up), in sync, and GitHub's branch
    // is still that bookmark's commit, wait for the branch to move before
    // fetching. A branch that already differs has moved, and the fetch
    // brings it; one with no bookmark here is not rebased or pushed from
    // here at all.
    let top_seat = placed
        .iter()
        .find(|p| p.raw_index == top)
        .and_then(|p| p.seat.as_ref());
    if let Some(seat) = top_seat {
        let above = prs
            .report
            .prs
            .iter()
            .filter(|pr| {
                pr.stack
                    .as_ref()
                    .is_some_and(|s| s.number == seat.number && s.position > seat.position)
            })
            .min_by_key(|pr| pr.stack.as_ref().map(|s| s.position));
        if let Some(above) = above {
            let bookmark = snapshot
                .bookmarks
                .iter()
                .find(|b| b.name == above.head_branch && b.is_local)
                .filter(|_| prs.of_this_repository(above));
            let here = bookmark.and_then(|b| snapshot.nodes.iter().find(|n| n.id == b.target));
            if bookmark.is_some_and(|b| b.sync != SyncState::Synced) {
                // A plan that merges is blocked before it gets here. This
                // is a merge someone already made: GitHub has rebased its
                // copy or is about to, and no order of steps prevents the
                // two copies. Say so before the fetch shows them.
                warnings.push(format!(
                    "\u{201c}{}\u{201d} (#{}) differs here from its branch on GitHub, and \
                     GitHub rebases its own copy of that branch once the pull request below \
                     it has merged. If the fetch brings that copy, the change exists twice: \
                     abandon the copy you do not want, point \u{201c}{}\u{201d} at the other, \
                     and land again",
                    above.head_branch, above.number, above.head_branch
                ));
            } else if here.is_some_and(|node| same_commit(&above.head_commit, &node.commit_id)) {
                actions.push(LandAction::AwaitRestack {
                    number: above.number,
                    bookmark: above.head_branch.clone(),
                    from_head: above.head_commit.clone(),
                    merged_here: merge_method.is_some(),
                });
            }
        }
    }

    actions.push(LandAction::FetchRemote {
        remote: repo.remote.clone(),
    });

    for (index, number) in landed {
        let raw = &raw_segments[*index];
        let (bottom_commit, top_commit) = segment_span(raw);
        actions.push(LandAction::CheckLanded {
            number: *number,
            bookmark: raw.bookmark.to_owned(),
            bottom_commit,
            top_commit,
        });
    }

    // The next open PR above the landed set points at trunk now. GitHub
    // retargets it automatically when the old base branch is deleted, and
    // always in a GitHub stack (where it refuses anyone else's retarget);
    // the executor re-checks and skips politely when that already
    // happened.
    //
    // Only the segment directly above qualifies. One further up, past a
    // segment that has no pull request, still contains that segment's
    // commits: pointed at trunk, its pull request would show and land
    // work nobody opened a pull request for.
    let next = placed
        .iter()
        .find(|p| p.raw_index == top + 1)
        .filter(|p| p.pr.is_some());
    let next_stacked = next.is_some_and(|p| p.seat.is_some());
    if let Some(next) = next {
        let pr = next.pr.as_ref().expect("next was selected for having a PR");
        if pr.base_branch != trunk && !next_stacked {
            actions.push(LandAction::RetargetPr {
                number: pr.number,
                bookmark: pr.head_branch.clone(),
                to_base: trunk.to_owned(),
            });
        }
    }

    // Someone else's pull requests on this stack. Land never merges one
    // and never pushes to its branch. One based on a branch this run
    // lands is pointed at trunk before the branch is deleted (GitHub
    // closes a pull request with its base branch), ahead of the rebase
    // and push like the stack's own next pull request.
    //
    // One in a GitHub stack is GitHub's to move and nobody else's: it
    // refuses a retarget there. In the stack this landing is part of,
    // GitHub moves and rebases what is left above a merge itself. A
    // GitHub stack of someone else's that starts on a branch this run
    // lands is another matter: nothing would move it, the branch could
    // not be deleted without closing its bottom pull request, and a
    // landed bookmark that stays is reconciled again by every later run.
    // That is stopped here, before anything merges.
    let landed_branches: Vec<&str> = landed
        .iter()
        .map(|(index, _)| raw_segments[*index].bookmark)
        .collect();
    let starts_on_what_lands = |other: &PrSummary| {
        other
            .stack
            .as_ref()
            .is_some_and(|seat| landed_branches.contains(&seat.base.as_str()))
    };
    let mut stacks_of_others: Vec<(u64, &str)> = others
        .iter()
        .filter(|other| starts_on_what_lands(other))
        .filter_map(|other| other.stack.as_ref())
        .map(|seat| (seat.number, seat.base.as_str()))
        .collect();
    stacks_of_others.sort_unstable();
    stacks_of_others.dedup();
    for (stack, base) in stacks_of_others {
        let members: Vec<String> = others
            .iter()
            .filter(|other| other.stack.as_ref().is_some_and(|seat| seat.number == stack))
            .map(|other| other.by_author())
            .collect();
        let one = members.len() == 1;
        blockers.push(LandBlocker::needs_user(format!(
            "{} {} in GitHub stack {stack}, a stack of {} own that starts on \
             \u{201c}{base}\u{201d}. GitHub lets no one else change a base inside a stack, so \
             {} cannot be pointed at \u{201c}{trunk}\u{201d}, and \u{201c}{base}\u{201d} could \
             not be deleted after landing without GitHub closing a pull request \u{2014} ask \
             {} to move that stack off \u{201c}{base}\u{201d}, or to dissolve it, and land then",
            jiji_core::name_list(&members),
            if one { "is" } else { "are" },
            if one { "its" } else { "their" },
            if one { "it" } else { "they" },
            if one { "its author" } else { "their authors" },
        )));
    }
    for other in others.iter().filter(|other| other.stack.is_none()) {
        if landed_branches.contains(&other.base_branch.as_str()) {
            actions.push(LandAction::RetargetOther {
                number: other.number,
                author: other.author.clone(),
                branch: other.head_branch.clone(),
                from_base: other.base_branch.clone(),
                to_base: trunk.to_owned(),
            });
        }
    }

    // Chains to rebase: every drawn child of any landed change that is
    // not itself landed. Usually exactly one — the next segment's bottom
    // change — but loose work off a mid-segment landed change gets its
    // own chain too: the abandon would otherwise reparent it onto stale
    // trunk history instead of the new trunk.
    let landed_ids: std::collections::HashSet<&str> = landed
        .iter()
        .flat_map(|(i, _)| raw_segments[*i].nodes.iter().map(|n| n.id.as_str()))
        .collect();
    // Nodes render children before parents, so one forward pass has every
    // node's children already counted when it is reached.
    let mut subtree_sizes: std::collections::HashMap<&str, u32> =
        std::collections::HashMap::new();
    for node in &snapshot.nodes {
        let own: u32 = 1 + snapshot
            .nodes
            .iter()
            .filter(|c| c.parents.contains(&node.id))
            .map(|c| subtree_sizes.get(c.id.as_str()).copied().unwrap_or(1))
            .sum::<u32>();
        subtree_sizes.insert(node.id.as_str(), own);
    }
    // Never settled history: a landed segment that is trunk history
    // already (see `landed_under`) has trunk's own commits above it too.
    // A change someone else's branch holds is the user's and moves like
    // any other.
    for child in snapshot.nodes.iter().filter(|n| {
        !n.is_settled()
            && !landed_ids.contains(n.id.as_str())
            && n.parents.iter().any(|p| landed_ids.contains(p.as_str()))
    }) {
        // The landed commits it sits on, which trunk replaces. Its other
        // parents stay.
        let off: Vec<String> = landed
            .iter()
            .flat_map(|(i, _)| raw_segments[*i].nodes.iter())
            .filter(|n| child.parents.contains(&n.id))
            .map(|n| n.commit_id.clone())
            .collect();
        actions.push(LandAction::RebaseOntoTrunk {
            root_change: child.id.clone(),
            moves: subtree_sizes.get(child.id.as_str()).copied().unwrap_or(1),
            off,
        });
    }

    // Push the rebased stack's tracked bookmarks so the remaining PRs show
    // the rebased commits. Untracked (never-pushed) bookmarks stay local —
    // publishing them is Publish's job.
    let live_bookmarks: Vec<String> = placed
        .iter()
        .filter(|p| p.raw_index > top)
        .filter(|p| {
            snapshot
                .bookmarks
                .iter()
                .any(|b| b.name == p.bookmark && b.remote.is_some())
        })
        .map(|p| p.bookmark.to_owned())
        .collect();
    if !live_bookmarks.is_empty() {
        actions.push(LandAction::PushStack {
            bookmarks: live_bookmarks,
        });
    }

    // What each of their pull requests will show afterwards, said before
    // anything runs. A pull request shows what its branch has that its
    // base does not, by commit; their branches keep this stack's commits
    // as they were. So one whose base landed by a squash or a rebase
    // shows the landed commits as its own, and one whose base this run
    // rebases and pushes shows the replaced ones, until its author
    // rebases it. (A merge commit lands the very commits, and changes
    // nothing for a pull request that sat on them.)
    if !others.is_empty() {
        let names = |prs: &[&PrSummary]| -> String {
            let listed: Vec<String> = prs.iter().map(|pr| pr.by_author()).collect();
            jiji_core::name_list(&listed)
        };
        let pushed: Vec<&str> = actions
            .iter()
            .filter_map(|action| match action {
                LandAction::PushStack { bookmarks } => Some(bookmarks),
                _ => None,
            })
            .flatten()
            .map(String::as_str)
            .collect();
        // Whether a landed branch reaches trunk with its own commits.
        let lands_as_it_is = |branch: &str| {
            merge_method == Some(MergeMethod::Merge)
                || (merge_method.is_none()
                    && landed.iter().any(|(index, _)| {
                        raw_segments[*index].bookmark == branch
                            && raw_segments[*index].nodes.iter().all(|n| n.is_settled())
                    }))
        };
        let in_this_stack: Vec<&PrSummary> = others
            .iter()
            .copied()
            .filter(|other| other.stack.is_some() && !starts_on_what_lands(other))
            .collect();
        let plain: Vec<&PrSummary> = others
            .iter()
            .copied()
            .filter(|other| other.stack.is_none())
            .collect();
        if !plain.is_empty() {
            let one = plain.len() == 1;
            let mut note = format!(
                "{} {} on this stack and {} someone else's: Land never merges {} and never \
                 pushes to {}",
                names(&plain),
                if one { "rests" } else { "rest" },
                if one { "is" } else { "are" },
                if one { "it" } else { "them" },
                if one { "its branch" } else { "their branches" },
            );
            // Those that will show more than their own changes after
            // this run, until their authors rebase.
            let mut stale: Vec<&PrSummary> = Vec::new();
            for other in &plain {
                let (who, base, branch) = (other.by_author(), &other.base_branch, &other.head_branch);
                if landed_branches.contains(&base.as_str()) {
                    if lands_as_it_is(base) {
                        note.push_str(&format!(
                            ". {who} is pointed at {trunk} before \u{201c}{base}\u{201d} is \
                             deleted, and goes on showing what it shows now: \
                             \u{201c}{base}\u{201d} lands with its own commits"
                        ));
                    } else {
                        note.push_str(&format!(
                            ". {who} is pointed at {trunk} before \u{201c}{base}\u{201d} is \
                             deleted, and then shows the landed commits its branch still \
                             carries as its own until its author rebases \
                             \u{201c}{branch}\u{201d}"
                        ));
                        stale.push(other);
                    }
                } else if pushed.contains(&base.as_str()) {
                    note.push_str(&format!(
                        ". {who} stays on \u{201c}{base}\u{201d}, and shows the commits this \
                         run replaces there as its own until its author rebases \
                         \u{201c}{branch}\u{201d}"
                    ));
                    stale.push(other);
                }
            }
            // There are two ways to spare their authors that, and the note
            // names the ones that are open. Taken over, a pull request is
            // rebased and landed from here. In a GitHub stack with this
            // chain, GitHub rebases its branch after each merge below it
            // (seen on the sandbox); that takes it sitting on top of the
            // chain, since a stack is one line. Neither is open for a pull
            // request from a fork, whose branch is in another repository.
            let takeable: Vec<&PrSummary> = stale
                .iter()
                .copied()
                .filter(|other| prs.of_this_repository(other))
                .collect();
            if !takeable.is_empty() {
                let one = takeable.len() == 1;
                let commands = takeable
                    .iter()
                    .map(|other| format!("take-over {}", other.number))
                    .collect::<Vec<_>>()
                    .join(", ");
                // By name where it is not all of them: the rest are from
                // forks.
                let lead = if takeable.len() == stale.len() {
                    format!(
                        "To spare {} that, take {} over first ({commands})",
                        if one { "its author" } else { "their authors" },
                        if one { "it" } else { "them" },
                    )
                } else {
                    format!(
                        "{} can be spared that: take {} over first ({commands})",
                        names(&takeable),
                        if one { "it" } else { "them" },
                    )
                };
                note.push_str(&format!(
                    ". {lead}: {} then rebased and landed from here, like a pull request of \
                     your own",
                    if one { "it is" } else { "each is" },
                ));
                let on_top = crate::submit::on_top_of(
                    snapshot,
                    prs,
                    raw_segments.last().map(|raw| raw.bookmark).unwrap_or_default(),
                );
                let stackable: Vec<&PrSummary> = takeable
                    .iter()
                    .copied()
                    .filter(|other| on_top.iter().any(|top| top.number == other.number))
                    .collect();
                if !stackable.is_empty() {
                    let one = stackable.len() == 1;
                    note.push_str(&format!(
                        ". Or link the chain as a GitHub stack before landing (publish \
                         --stack takes {} in, on top): GitHub then rebases {} itself after \
                         each merge below {}",
                        names(&stackable),
                        if one { "its branch" } else { "their branches" },
                        if one { "it" } else { "them" },
                    ));
                }
            }
            let from_forks: Vec<&PrSummary> = stale
                .iter()
                .copied()
                .filter(|other| !prs.of_this_repository(other))
                .collect();
            if !from_forks.is_empty() {
                let one = from_forks.len() == 1;
                note.push_str(&format!(
                    ". {} {} from a fork, whose branch is in another repository: {} cannot be \
                     taken over",
                    names(&from_forks),
                    if one { "is" } else { "are" },
                    if one { "it" } else { "they" },
                ));
            }
            warnings.push(note);
        }
        if !in_this_stack.is_empty() {
            warnings.push(format!(
                "{} {} in the same GitHub stack and {} someone else's: Land never merges \
                 {}, and GitHub moves and rebases what is left of a stack itself",
                names(&in_this_stack),
                if in_this_stack.len() == 1 { "is" } else { "are" },
                if in_this_stack.len() == 1 { "is" } else { "are" },
                if in_this_stack.len() == 1 { "it" } else { "them" },
            ));
        }
    }

    // Clean up each landed segment: the bookmarks first, bottom-up (here
    // and on the remote), then the now-redundant local changes, top-down.
    let landed_placed: Vec<&PlacedSegment> = placed
        .iter()
        .filter(|p| landed.iter().any(|(index, _)| *index == p.raw_index))
        .collect();
    for p in &landed_placed {
        actions.push(LandAction::CleanupBookmark {
            bookmark: p.bookmark.to_owned(),
            commit: segment_span(&raw_segments[p.raw_index]).1,
        });
    }
    if merge_method != Some(MergeMethod::Merge) {
        // The top segment first. Abandoning a change rewrites everything
        // above it (jj rebases the descendants onto its parent), and the
        // commits above would then no longer be the ones this plan names:
        // they would be left behind as if someone had edited them (seen
        // on the sandbox with three pull requests landing in one request).
        for p in landed_placed.iter().rev() {
            if p.change_ids.contains(&snapshot.working_copy) {
                warnings.push(format!(
                    "the working copy sits on \u{201c}{}\u{201d}'s landed changes; it \
                     respawns as a fresh empty change when they are swept",
                    p.bookmark
                ));
            }
            let mut newest_first = p.change_ids.clone();
            newest_first.reverse();
            actions.push(LandAction::AbandonLanded {
                bookmark: p.bookmark.to_owned(),
                change_ids: newest_first,
                commits: raw_segments[p.raw_index]
                    .nodes
                    .iter()
                    .rev()
                    .map(|n| n.commit_id.clone())
                    .collect(),
            });
        }
    }

    // The run's coda: arm auto-merge on the next PR — one level up only,
    // higher PRs still point at branches this stack rewrites — so GitHub
    // lands it as its rebased checks pass. Last on purpose: a refused
    // hand-off must not skip the cleanup above. Skipped for drafts; the
    // run that lands them promotes them deliberately. Skipped in a GitHub
    // stack, which Jiji merges itself.
    if let (Some(method), Some(next), false) = (chain_method, next, next_stacked) {
        let pr = next.pr.as_ref().expect("next was selected for having a PR");
        // Not for a draft, and not for a segment that carries a conflict
        // (see the candidate's own check).
        let conflicted = raw_segments[next.raw_index]
            .nodes
            .iter()
            .any(|n| n.has_conflict);
        if !pr.is_draft && !conflicted {
            let (commit_title, commit_message) =
                merge_message(method, pr, &raw_segments[next.raw_index].nodes);
            actions.push(LandAction::EnableAutoMerge {
                number: pr.number,
                bookmark: pr.head_branch.clone(),
                method,
                expected_head: None,
                commit_title,
                commit_message,
            });
            warnings.push(format!(
                "#{} auto-merges once its rebased checks pass — run Land again \
                 afterwards to reconcile (an auto-land job does this itself)",
                pr.number
            ));
        }
    }
    actions
}
