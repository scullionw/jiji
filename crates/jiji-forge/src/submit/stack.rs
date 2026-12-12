//! Order one repository's branch updates around GitHub's PR and stack rules.

use super::*;

pub(super) fn finish(
    plan: &mut SubmitPlan,
    snapshot: &RepoSnapshot,
    prs: &RepoPrState,
    planned: &[PlannedSegment<'_>],
    foreign: Option<&str>,
    comments: &dyn StackCommentSource,
    pending: Pending,
) -> Result<(), ForgeError> {
    let SubmitPlan {
        options,
        segments,
        head_bookmark,
        warnings,
        blockers,
        actions,
        ..
    } = plan;
    let Pending {
        pushes,
        creates,
        text_actions,
        rebases,
        live,
    } = pending;
    // GitHub auto-closes a PR if its head becomes reachable from its base.
    // Park affected PRs on trunk until both sides of a reorder have moved.
    let trunk = snapshot.trunk_bookmark.as_str();
    let pushing = !pushes.is_empty();

    let pushed: std::collections::HashSet<&str> = pushes
        .iter()
        .filter_map(|action| match action {
            SubmitAction::Push { bookmark, .. } => Some(bookmark.as_str()),
            _ => None,
        })
        .collect();
    let theirs: Vec<&TakenOver> = segments
        .iter()
        .filter(|segment| pushed.contains(segment.bookmark.as_str()))
        .filter_map(|segment| segment.taken_over.as_ref())
        .collect();
    if let Some(note) = crate::takeover::pushes_their_branch(&theirs) {
        warnings.push(note);
    }
    // Follow all parents, including a merged branch and tagged commits.
    let by_id: std::collections::HashMap<&str, &GraphNode> =
        snapshot.nodes.iter().map(|n| (n.id.as_str(), n)).collect();
    let pushed_to = |branch: &str| -> Option<&GraphNode> {
        pushed.contains(branch).then(|| {
            planned
                .iter()
                .find(|seg| seg.name == branch)
                .and_then(|seg| seg.nodes.last().copied())
        })?
    };
    let contains = |from: &GraphNode, commit: &str| -> bool {
        let mut queue = vec![from];
        let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
        while let Some(node) = queue.pop() {
            if !seen.insert(node.id.as_str()) {
                continue;
            }
            if crate::land::same_commit(commit, &node.commit_id) {
                return true;
            }
            queue.extend(
                node.parents
                    .iter()
                    .filter_map(|p| by_id.get(p.as_str()).copied()),
            );
        }
        false
    };
    // A multi-branch push can succeed partially. Check both the new base
    // against the old head and the new head against the old base.
    let at_risk = |pr: &PrSummary| -> bool {
        let under_new_base =
            pushed_to(&pr.base_branch).is_some_and(|base| contains(base, &pr.head_commit));
        let own_head = prs
            .of_this_repository(pr)
            .then(|| pushed_to(&pr.head_branch))
            .flatten();
        let in_old_base = own_head.is_some_and(|head| {
            match prs.by_branch.get(&pr.base_branch) {
                Some(below) => snapshot
                    .nodes
                    .iter()
                    .find(|n| crate::land::same_commit(&below.head_commit, &n.commit_id))
                    .is_some_and(|base| contains(base, &head.commit_id)),
                // Where a branch stands on GitHub is known here through
                // its own pull request. A base that has none, and that
                // this publish moves, could be anywhere: at risk.
                None => pushed.contains(pr.base_branch.as_str()),
            }
        });
        under_new_base || in_old_base
    };
    // A synced base at another commit on GitHub moved after the last
    // fetch. Its ancestry is unknown until we fetch it.
    for (name, pr) in live
        .iter()
        .filter_map(|(name, pr)| pr.as_ref().map(|pr| (name, pr)))
    {
        if !pushed.contains(name.as_str()) || pushed.contains(pr.base_branch.as_str()) {
            continue;
        }
        let here = snapshot
            .bookmarks
            .iter()
            .find(|b| b.name == pr.base_branch && b.is_local && b.sync == SyncState::Synced)
            .and_then(|b| by_id.get(b.target.as_str()));
        let (Some(below), Some(here)) = (prs.by_branch.get(&pr.base_branch), here) else {
            continue;
        };
        if !crate::land::same_commit(&below.head_commit, &here.commit_id) {
            blockers.push(format!(
                "\u{201c}{}\u{201d} is at {} on GitHub and at {} here: something pushed to it \
                 since the last fetch. Pushing \u{201c}{name}\u{201d} against a base that moved \
                 could put #{} inside it, and GitHub would close #{} as merged \u{2014} fetch, \
                 look at what arrived, and publish again",
                pr.base_branch,
                &below.head_commit[..below.head_commit.len().min(here.commit_id.len().max(8))],
                here.commit_id,
                pr.number,
                pr.number,
            ));
        }
    }
    // In the chain being published it is parked like a base change, and
    // put back on the same base afterwards.
    let slid: Vec<(u64, String, String)> = live
        .iter()
        .filter_map(|(name, pr)| pr.as_ref().map(|pr| (name, pr)))
        .filter(|(_, pr)| !rebases.iter().any(|r| r.0 == pr.number) && at_risk(pr))
        .map(|(name, pr)| (pr.number, name.clone(), pr.base_branch.clone()))
        .collect();
    // We cannot park PRs outside the selected chain.
    let own_branches: Vec<&str> = planned.iter().map(|seg| seg.name.as_str()).collect();
    let others = crate::pr::others_on(snapshot, prs, &own_branches);
    let is_other = |pr: &PrSummary| others.iter().any(|other| other.number == pr.number);
    for pr in &prs.report.prs {
        if prs.of_this_repository(pr) && planned.iter().any(|seg| seg.name == pr.head_branch) {
            continue;
        }
        if !at_risk(pr) {
            continue;
        }
        if is_other(pr) {
            let or_take_over = if prs.of_this_repository(pr) {
                format!(
                    ", or take that pull request over first (take-over {}) and publish \
                     through it",
                    pr.number
                )
            } else {
                String::new()
            };
            blockers.push(format!(
                "publishing through \u{201c}{head_bookmark}\u{201d} would push \
                 \u{201c}{}\u{201d} onto the commits of {} (\u{201c}{}\u{201d}), which is \
                 based on it, and GitHub would close {} as merged into \u{201c}{}\u{201d}. That \
                 pull request is someone else's: its branch is not a bookmark here, and no \
                 publish from here can move it out of the way. Move \u{201c}{}\u{201d} back off \
                 those commits{or_take_over}",
                pr.base_branch,
                pr.by_author(),
                pr.head_branch,
                pr.by_author(),
                pr.base_branch,
                pr.base_branch,
            ));
        } else {
            blockers.push(format!(
                "publishing through \u{201c}{head_bookmark}\u{201d} would push \
                 \u{201c}{}\u{201d} onto the commits of #{} (\u{201c}{}\u{201d}), which is \
                 based on it, and GitHub would close #{} as merged — publish through \
                 \u{201c}{}\u{201d} instead, so its own branch moves too",
                pr.base_branch, pr.number, pr.head_branch, pr.number, pr.head_branch
            ));
        }
    }
    // Rewriting the base makes dependent PRs show the replaced commits.
    let replaces = |branch: &str| {
        pushed.contains(branch)
            && snapshot.bookmarks.iter().any(|b| {
                b.name == branch
                    && b.is_local
                    && matches!(b.sync, SyncState::Diverged | SyncState::Behind)
            })
    };
    for other in &others {
        // The branch of the stack it rests on, through any of the others
        // it is based on.
        // (Through this repository's branches only, and never twice
        // through the same one: a pull request from a fork can have the
        // branch name of its own base.)
        let mut base = other.base_branch.as_str();
        let mut through: Vec<&str> = Vec::new();
        while let Some(below) = others
            .iter()
            .find(|o| prs.of_this_repository(o) && o.head_branch == base)
        {
            if through.contains(&base) {
                break;
            }
            through.push(base);
            base = below.base_branch.as_str();
        }
        if replaces(base) {
            warnings.push(format!(
                "{} (\u{201c}{}\u{201d}) is someone else's pull request on \u{201c}{base}\u{201d}, \
                 and this push replaces commits under it: it shows the replaced commits as \
                 its own until its branch is rebased. Nothing here pushes to \
                 \u{201c}{}\u{201d}: rebasing it is its author's to do",
                other.by_author(),
                other.head_branch,
                other.head_branch
            ));
        }
    }

    // GitHub's own stack, when this chain is (or is to become) one. It
    // refuses a retarget inside a stack, so every pull request that is
    // retargeted at all counts as moving.
    let moving: Vec<u64> = rebases
        .iter()
        .map(|r| r.0)
        .chain(slid.iter().map(|s| s.0))
        .collect();
    // What sits on top of the chain as it will stand: on its top segment
    // that has, or gets, a pull request.
    let on_top = live
        .last()
        .map(|(top, _)| on_top_of(snapshot, prs, top))
        .unwrap_or_default();
    let (unstacks, link) = plan_stack_link(
        &live,
        &moving,
        &prs.report.prs,
        &on_top,
        options.stack,
        !creates.is_empty(),
        warnings,
    );
    if let Some(pr) = foreign.and_then(|name| prs.by_branch.get(name)) {
        if unstacks.iter().any(|action| {
            matches!(action, SubmitAction::Unstack { members, .. } if members.contains(&pr.number))
        }) {
            blockers.push(format!(
                "This would unlink the base pull request #{} from its GitHub stack. Wait for it to land first.",
                pr.number
            ));
        }
    }
    let mut parked: Vec<SubmitAction> = Vec::new();
    let mut retargets: Vec<SubmitAction> = Vec::new();
    for (number, bookmark, base) in slid {
        parked.push(SubmitAction::RetargetPr {
            number,
            bookmark: bookmark.clone(),
            from_base: base.clone(),
            to_base: trunk.to_owned(),
        });
        retargets.push(SubmitAction::RetargetPr {
            number,
            bookmark,
            from_base: trunk.to_owned(),
            to_base: base,
        });
    }
    for (number, bookmark, from_base, to_base) in rebases {
        if !pushing || from_base == trunk {
            retargets.push(SubmitAction::RetargetPr {
                number,
                bookmark,
                from_base,
                to_base,
            });
            continue;
        }
        parked.push(SubmitAction::RetargetPr {
            number,
            bookmark: bookmark.clone(),
            from_base,
            to_base: trunk.to_owned(),
        });
        if to_base != trunk {
            retargets.push(SubmitAction::RetargetPr {
                number,
                bookmark,
                from_base: trunk.to_owned(),
                to_base,
            });
        }
    }
    if parked.iter().any(|a| {
        retargets
            .iter()
            .any(|b| retarget_number(a) == retarget_number(b))
    }) {
        warnings.push(format!(
            "pull requests that this push would put inside their own base branch point \
             at \u{201c}{trunk}\u{201d} while the branches are pushed, and at their bases \
             again afterwards — GitHub closes a pull request as merged the moment its \
             branch turns up inside its base"
        ));
    }

    // Unlink before retargeting. Relink only after the new heads and bases exist.
    let creating = !creates.is_empty();
    actions.extend(unstacks);
    actions.extend(parked);
    actions.extend(pushes);
    actions.extend(creates);
    actions.extend(retargets);
    actions.extend(text_actions);

    // With all PR numbers known, compare the exact comment before planning a write.
    let entries: Vec<StackEntry> = live
        .iter()
        .map(|(name, pr)| StackEntry {
            bookmark: name.clone(),
            number: pr.as_ref().map(|pr| pr.number),
            url: pr.as_ref().map(|pr| pr.url.clone()),
        })
        .collect();
    let before = actions.len();
    for (name, pr) in &live {
        let number = pr.as_ref().map(|pr| pr.number);
        let existing = number
            .map(|n| comments.stack_comment(n))
            .transpose()?
            .flatten();
        match &existing {
            Some(old) if !creating && old.body == comment_body(&entries, old, name) => continue,
            None if live.len() == 1 => continue,
            _ => {}
        }
        actions.push(SubmitAction::SyncStackComment {
            bookmark: name.clone(),
            number,
            create: existing.is_none(),
        });
    }
    plan.stack_comment_preview =
        (actions.len() > before).then(|| render_stack_comment(&entries, &[], None));
    actions.extend(link);
    Ok(())
}

fn retarget_number(action: &SubmitAction) -> Option<u64> {
    match action {
        SubmitAction::RetargetPr { number, .. } => Some(*number),
        _ => None,
    }
}

/// Whether the open pull requests in `open` are every open member of
/// GitHub stack `stack`: the lowest of them is based on the stack's own
/// base (members below it have merged; a stack lands from the bottom),
/// the highest sits in the stack's last seat, and none is missing in
/// between.
pub(crate) fn sees_whole_stack(open: &[PrSummary], stack: u64) -> bool {
    let mut seats: Vec<(&PrSummary, &crate::pr::StackSeat)> = open
        .iter()
        .filter_map(|pr| {
            pr.stack
                .as_ref()
                .filter(|s| s.number == stack)
                .map(|s| (pr, s))
        })
        .collect();
    seats.sort_by_key(|(_, seat)| seat.position);
    let (Some((bottom, low)), Some((_, high))) = (seats.first(), seats.last()) else {
        return false;
    };
    bottom.base_branch == low.base
        && high.position == high.size
        && seats
            .windows(2)
            .all(|pair| pair[1].1.position == pair[0].1.position + 1)
}

/// Someone else's pull requests that sit on top of `head`, the top branch
/// of a chain, as one line: the one based on `head`, the one based on
/// that one's branch, and so on up. These are the ones a GitHub stack of
/// the chain can take in, and in a stack GitHub rebases their branches
/// itself after each merge below (seen on the sandbox), so they go on
/// showing only their own changes.
///
/// Plain ones of this repository only: one that is in a stack already is
/// where it is, and a fork's branch is in another repository. The line
/// ends where two rest on the same branch, because a stack is one line.
/// And nothing is on top of a chain that goes on above `head` here: a
/// bookmark of the user's up there means theirs is beside the chain.
pub(crate) fn on_top_of<'a>(
    snapshot: &RepoSnapshot,
    prs: &'a RepoPrState,
    head: &str,
) -> Vec<&'a PrSummary> {
    let Some(at) = snapshot
        .bookmarks
        .iter()
        .find(|b| b.is_local && b.name == head)
        .map(|b| b.target.as_str())
    else {
        return Vec::new();
    };
    // Nodes come children before parents: one pass from the bottom up
    // finds everything that has `at` below it.
    let mut above: Vec<&str> = Vec::new();
    for node in snapshot.nodes.iter().rev() {
        if node
            .parents
            .iter()
            .any(|p| p == at || above.contains(&p.as_str()))
        {
            above.push(node.id.as_str());
        }
    }
    let goes_on = snapshot
        .bookmarks
        .iter()
        .any(|b| b.is_local && !b.is_trunk && above.contains(&b.target.as_str()));
    if goes_on {
        return Vec::new();
    }
    let others = crate::pr::others_on(snapshot, prs, &[head]);
    let mut line: Vec<&PrSummary> = Vec::new();
    let mut base = head;
    loop {
        let mut on_it = others.iter().filter(|pr| pr.base_branch == base);
        let (Some(next), None) = (on_it.next(), on_it.next()) else {
            break;
        };
        if next.stack.is_some() || !prs.of_this_repository(next) {
            break;
        }
        line.push(next);
        base = next.head_branch.as_str();
    }
    line
}

/// What a plan does about GitHub's own stack: the stacks to dissolve
/// before anything is retargeted, and the link to make at the end.
///
/// `live` is the chain as it will stand, bottom-up, each segment with its
/// existing pull request; `moving` the pull requests this plan retargets
/// at any point; `open` every open pull request GitHub answered, which is
/// how the stack's members outside this chain are known. An existing
/// stack is left alone when it already is the chain, extended when the
/// chain only grew on top of it (the one change the stacks API has), and
/// otherwise dissolved and linked again. Linking again takes back the
/// pull requests above the published head that still chain on top of it;
/// any other member the new stack cannot hold is named in a warning.
///
/// `on_top` are someone else's pull requests that sit on top of the chain
/// ([`on_top_of`]). A link that is asked for outright takes them in, on
/// top, and says so by number and author: that is how a pull request of
/// theirs is spared showing landed commits. A stack that is only kept in
/// step, or linked because of the setting, does not reach for them.
fn plan_stack_link(
    live: &[(String, Option<PrSummary>)],
    moving: &[u64],
    open: &[PrSummary],
    on_top: &[&PrSummary],
    wanted: StackLink,
    opens_a_pr: bool,
    warnings: &mut Vec<String>,
) -> (Vec<SubmitAction>, Option<SubmitAction>) {
    let take_in: Vec<u64> = match wanted {
        StackLink::Link => on_top.iter().map(|pr| pr.number).collect(),
        _ => Vec::new(),
    };
    let taking_in = |warnings: &mut Vec<String>| {
        let listed: Vec<String> = on_top.iter().map(|pr| pr.by_author()).collect();
        let one = listed.len() == 1;
        warnings.push(format!(
            "{} {} on top of this chain and {} someone else's: {} into the GitHub stack with \
             it. In a stack GitHub rebases {} itself after each merge below, so {} on \
             showing only {} own changes; and {} cannot be changed while {} in the stack",
            match listed.as_slice() {
                [one] => one.clone(),
                [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
                [] => unreachable!("only called with some to take in"),
            },
            if one { "sits" } else { "sit" },
            if one { "is" } else { "are" },
            if one { "it goes" } else { "they go" },
            if one { "its branch" } else { "their branches" },
            if one { "it goes" } else { "they go" },
            if one { "its" } else { "their" },
            if one { "its base" } else { "their bases" },
            if one { "it is" } else { "they are" },
        ));
    };
    let seat =
        |entry: &(String, Option<PrSummary>)| entry.1.as_ref().and_then(|pr| pr.stack.clone());
    let mut stacks: Vec<u64> = live
        .iter()
        .filter_map(|e| seat(e).map(|s| s.number))
        .collect();
    stacks.sort_unstable();
    stacks.dedup();
    let dissolve = |stacks: &[u64]| -> Vec<SubmitAction> {
        stacks
            .iter()
            .map(|stack| {
                let mut members: Vec<(u32, u64)> = open
                    .iter()
                    .filter_map(|pr| {
                        let seat = pr.stack.as_ref().filter(|s| s.number == *stack)?;
                        Some((seat.position, pr.number))
                    })
                    .collect();
                members.sort_unstable();
                SubmitAction::Unstack {
                    stack: *stack,
                    members: members.into_iter().map(|(_, number)| number).collect(),
                }
            })
            .collect()
    };
    // Members of the stacks being dissolved that this chain does not
    // reach, lowest seat first. (By pull request, not by branch name: a
    // member is the chain's own when it is the pull request of one of
    // its segments.)
    let outside = || -> Vec<&PrSummary> {
        let mut outside: Vec<&PrSummary> = open
            .iter()
            .filter(|pr| {
                pr.stack
                    .as_ref()
                    .is_some_and(|s| stacks.contains(&s.number))
                    && !live
                        .iter()
                        .any(|(_, own)| own.as_ref().is_some_and(|own| own.number == pr.number))
            })
            .collect();
        outside.sort_by_key(|pr| pr.stack.as_ref().map(|s| (s.number, s.position)));
        outside
    };
    // By number and author: a member this chain does not reach may be
    // someone else's pull request, added to the stack above this one.
    let named = |prs: &[&PrSummary]| -> String {
        let listed: Vec<String> = prs.iter().map(|pr| pr.by_author()).collect();
        match listed.as_slice() {
            [] => String::new(),
            [one] => one.clone(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
        }
    };
    let stack_names = || crate::land::number_list(stacks.iter().copied()).replace('#', "");
    let leaving = |left: &[&PrSummary], warnings: &mut Vec<String>| {
        if left.is_empty() {
            return;
        }
        warnings.push(format!(
            "{} {} in GitHub stack {} but not in this chain as it now stands, and \
             {} the stack when it is dissolved",
            named(left),
            if left.len() == 1 { "is" } else { "are" },
            stack_names(),
            if left.len() == 1 { "leaves" } else { "leave" },
        ));
    };

    match wanted {
        StackLink::Unlink => {
            // Asked for outright. The members this chain does not reach
            // go out with the rest; each stays open on the base it has.
            let also = outside();
            if !also.is_empty() {
                warnings.push(format!(
                    "dissolving GitHub stack {} takes {} out of it too: {} open, as a \
                     plain pull request on the base {} now",
                    stack_names(),
                    named(&also),
                    if also.len() == 1 {
                        "it stays"
                    } else {
                        "they stay"
                    },
                    if also.len() == 1 {
                        "it has"
                    } else {
                        "they have"
                    },
                ));
            }
            return (dissolve(&stacks), None);
        }
        StackLink::Follow if stacks.is_empty() => return (Vec::new(), None),
        // The setting is about new stacks: a plain chain that only
        // changes stays plain, however often it is published. One that
        // gains a pull request is linked then.
        StackLink::LinkNew if stacks.is_empty() && !opens_a_pr => return (Vec::new(), None),
        StackLink::Follow | StackLink::Link | StackLink::LinkNew => {}
    }
    // One pull request of the chain's own is enough for a stack when
    // someone else's sits on top of it and is taken in.
    if live.is_empty() || live.len() + take_in.len() < 2 {
        if wanted == StackLink::Link {
            warnings.push(
                "a GitHub stack needs at least two pull requests; this one stays a \
                 single pull request"
                    .to_owned(),
            );
        }
        // A lone pull request left in a stack that changes shape still
        // has to leave it to be retargeted.
        let moved = live.iter().any(|(_, pr)| {
            pr.as_ref()
                .is_some_and(|pr| pr.stack.is_some() && moving.contains(&pr.number))
        });
        if moved {
            leaving(&outside(), warnings);
        }
        return (if moved { dissolve(&stacks) } else { Vec::new() }, None);
    }
    if stacks.is_empty() {
        if !take_in.is_empty() {
            taking_in(warnings);
        }
        return (
            Vec::new(),
            Some(SubmitAction::LinkStack {
                bookmarks: live.iter().map(|(name, _)| name.clone()).collect(),
                onto: None,
                above: take_in,
            }),
        );
    }

    // The existing stack is still this chain when its pull requests are
    // the chain's bottom, in order, in consecutive seats, none of them
    // retargeted. Anything above them in the chain is then new and can be
    // added on top, provided the stack ends where they do.
    let seated = live.iter().take_while(|e| seat(e).is_some()).count();
    let rest_unseated = live[seated..].iter().all(|e| seat(e).is_none());
    let seats: Vec<_> = live[..seated].iter().filter_map(seat).collect();
    let in_order = stacks.len() == 1
        && rest_unseated
        && seats
            .windows(2)
            .all(|pair| pair[1].position == pair[0].position + 1)
        && !live[..seated]
            .iter()
            .any(|(_, pr)| pr.as_ref().is_some_and(|pr| moving.contains(&pr.number)));
    let top = seats.last();
    let ends_here = top.is_some_and(|top| top.position == top.size);
    if in_order && seated == live.len() && !(ends_here && !take_in.is_empty()) {
        return (Vec::new(), None);
    }
    if in_order && ends_here {
        if !take_in.is_empty() {
            taking_in(warnings);
        }
        return (
            Vec::new(),
            Some(SubmitAction::LinkStack {
                bookmarks: live[seated..]
                    .iter()
                    .map(|(name, _)| name.clone())
                    .collect(),
                onto: Some(stacks[0]),
                above: take_in,
            }),
        );
    }

    // Dissolve and link again. The stack may go on above the published
    // head, in pull requests this chain does not reach. Those that still
    // chain on top of the head (each based on the branch of the one
    // below, starting from the head's) go back in, in that order.
    let mut left = outside();
    let mut above: Vec<u64> = Vec::new();
    let mut base = live
        .last()
        .map(|(name, _)| name.as_str())
        .unwrap_or_default();
    let mut back_on_top: Vec<&PrSummary> = Vec::new();
    while let Some(at) = left.iter().position(|pr| pr.base_branch == base) {
        let pr = left.remove(at);
        above.push(pr.number);
        back_on_top.push(pr);
        base = pr.head_branch.as_str();
    }
    if !back_on_top.is_empty() {
        warnings.push(format!(
            "{} {} above this chain in GitHub stack {}: the stack is dissolved to \
             change shape and linked again with {} back on top",
            named(&back_on_top),
            if back_on_top.len() == 1 {
                "sits"
            } else {
                "sit"
            },
            stack_names(),
            if back_on_top.len() == 1 { "it" } else { "them" },
        ));
    }
    leaving(&left, warnings);
    // Nothing of the old stack goes back on top: what sits there now and
    // was asked in comes instead.
    if above.is_empty() && !take_in.is_empty() {
        taking_in(warnings);
        above = take_in;
    }
    (
        dissolve(&stacks),
        Some(SubmitAction::LinkStack {
            bookmarks: live.iter().map(|(name, _)| name.clone()).collect(),
            onto: None,
            above,
        }),
    )
}
