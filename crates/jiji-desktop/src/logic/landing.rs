//! How the landing page reads a stack: each pull request's gates (its
//! branch against GitHub's, its checks, its review), what the plan on
//! screen does to it this round, and the verdict that heads the page. The
//! plans are jiji-forge's; this only reads them, with no UI types.

use std::collections::HashMap;

use jiji_core::snapshot::{BookmarkState, SyncState};
use jiji_forge::{
    ChecksRollup, LandAction, LandPlan, LandSegment, LandSegmentStatus, MergeMethod, PrSummary,
    ReviewDecision, ShipAction, ShipPlan, SubmitAction, SubmitPlan,
};

use super::inspect::Tone;
use super::text::{counted, plural_s};

/// A gate's light: what one condition says about a pull request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Light {
    /// Met.
    Pass,
    /// Not yet, and waiting is all it takes.
    Wait,
    /// Not met until someone acts.
    Fail,
    /// Not asked, or nothing to say.
    Off,
}

/// One gate of a pull request, as its column shows it: the light, a word
/// or two, and the sentence its tooltip carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Gate {
    pub light: Light,
    pub word: &'static str,
    pub detail: String,
}

fn gate(light: Light, word: &'static str, detail: impl Into<String>) -> Gate {
    Gate {
        light,
        word,
        detail: detail.into(),
    }
}

/// Whether a segment's branch is where GitHub has it: what has to hold
/// before anything merges, so what lands is what is here.
pub fn sync_gate(bookmark: Option<&str>, bookmarks: &[BookmarkState], has_pr: bool) -> Gate {
    let Some(name) = bookmark else {
        return gate(
            Light::Off,
            "New",
            "This segment has no branch yet: publishing names one and pushes it",
        );
    };
    let Some(state) = bookmarks.iter().find(|b| b.name == name && b.is_local) else {
        return if has_pr || bookmarks.iter().any(|b| b.name == name) {
            gate(
                Light::Off,
                "Remote",
                format!("{name} is on the remote and is not a bookmark here"),
            )
        } else {
            gate(
                Light::Off,
                "Unknown",
                format!("{name} is not a bookmark here"),
            )
        };
    };
    match state.sync {
        SyncState::Synced => gate(
            Light::Pass,
            "In sync",
            format!("{name} is where its branch on the remote is"),
        ),
        SyncState::Ahead => gate(
            Light::Fail,
            "Ahead",
            format!(
                "{name} changed here since it was last pushed: push to update the remote"
            ),
        ),
        SyncState::Behind => gate(
            Light::Wait,
            "Behind",
            format!("{name}'s branch on the remote has commits this repository has not fetched"),
        ),
        SyncState::Diverged => gate(
            Light::Fail,
            "Diverged",
            format!("{name} and its branch on the remote each moved since they last matched"),
        ),
        SyncState::LocalOnly if has_pr => gate(
            Light::Fail,
            "Not pushed",
            format!("{name} does not track its branch on the remote"),
        ),
        SyncState::LocalOnly => gate(
            Light::Off,
            "Not pushed",
            format!("{name} is only here: publishing pushes it"),
        ),
        SyncState::RemoteOnly => gate(
            Light::Off,
            "Remote",
            format!("{name} is only on the remote"),
        ),
    }
}

/// The pull request's checks, GitHub's own rollup.
pub fn checks_gate(pr: Option<&PrSummary>) -> Gate {
    let Some(pr) = pr else {
        return gate(Light::Off, "—", "No pull request yet");
    };
    match pr.checks {
        ChecksRollup::Passing => gate(Light::Pass, "Passing", "Every check passed"),
        ChecksRollup::Pending => gate(Light::Wait, "Running", "Checks are still running"),
        ChecksRollup::Failing => gate(Light::Fail, "Failing", "A check failed"),
        ChecksRollup::None => gate(Light::Off, "None", "No checks run on this pull request"),
    }
}

/// The pull request's review decision.
pub fn review_gate(pr: Option<&PrSummary>) -> Gate {
    let Some(pr) = pr else {
        return gate(Light::Off, "—", "No pull request yet");
    };
    match pr.review {
        ReviewDecision::Approved => gate(Light::Pass, "Approved", "Approved by a reviewer"),
        ReviewDecision::ReviewRequired => gate(
            Light::Wait,
            "Needed",
            "A review is required and not given yet",
        ),
        ReviewDecision::ChangesRequested => gate(
            Light::Fail,
            "Changes requested",
            "A reviewer asked for changes",
        ),
        ReviewDecision::None => gate(
            Light::Off,
            "Not required",
            "The repository does not require a review",
        ),
    }
}

/// One pull request's standing in a word of light, for the stack list's
/// blocks: met when its checks and review are, held when one of them
/// failed, waiting while one is out, off with no pull request or as a
/// draft.
pub fn health(pr: Option<&PrSummary>) -> Light {
    let Some(pr) = pr else {
        return Light::Off;
    };
    let (checks, review) = (checks_gate(Some(pr)).light, review_gate(Some(pr)).light);
    if checks == Light::Fail || review == Light::Fail {
        Light::Fail
    } else if pr.is_draft {
        Light::Off
    } else if checks == Light::Wait || review == Light::Wait {
        Light::Wait
    } else {
        Light::Pass
    }
}

/// Whether publishing would clear what keeps the stack from landing: a
/// branch that changed here since its last push, or one never pushed.
pub fn needs_publish<'a>(
    bookmarks: impl IntoIterator<Item = Option<&'a str>>,
    states: &[BookmarkState],
) -> bool {
    bookmarks.into_iter().any(|bookmark| match bookmark {
        None => true,
        Some(name) => states
            .iter()
            .find(|state| state.name == name && state.is_local)
            .is_some_and(|state| matches!(state.sync, SyncState::Ahead | SyncState::LocalOnly)),
    })
}

/// What a round does to one segment, as the ledger's last column says
/// it: a short phrase, the word under it, and whether it happens now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Note {
    pub kind: NoteKind,
    pub text: String,
    pub detail: Option<String>,
}

/// The kind of thing that happens, which picks the column's glyph and
/// tone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteKind {
    /// It merges, or GitHub is handed it to merge, in this round.
    Lands,
    /// It landed; this round may tidy up after it.
    Landed,
    /// It moves: rebased, pushed, retargeted.
    Moves,
    /// It waits for GitHub: checks running, a review to come.
    Waits,
    /// It lands on a later round, once what is below it is in.
    Queued,
    /// It cannot go until something is fixed.
    Blocked,
    /// Publishing pushes or opens it.
    Publishes,
    /// Nothing to do.
    Settled,
}

fn note(kind: NoteKind, text: impl Into<String>, detail: Option<String>) -> Note {
    Note {
        kind,
        text: text.into(),
        detail,
    }
}

/// What landing does to one segment, keyed by bookmark: the plan's
/// actions sorted to the segments they touch, read with each segment's
/// place in the landing story.
pub fn land_notes(plan: &LandPlan) -> HashMap<String, Note> {
    #[derive(Default)]
    struct Touch {
        merge: Option<(MergeMethod, Vec<u64>)>,
        lands_with: Option<(u64, MergeMethod)>,
        auto_merge: Option<MergeMethod>,
        queue: Option<MergeMethod>,
        ready: bool,
        rebase: bool,
        push: bool,
        retarget: Option<String>,
        restack: bool,
        tidy: bool,
    }
    let mut touches: HashMap<&str, Touch> = HashMap::new();
    // A rebase moves its root and everything above it.
    let rebased_from = plan.actions.iter().find_map(|action| match action {
        LandAction::RebaseOntoTrunk { root_change, .. } => plan
            .segments
            .iter()
            .position(|segment| segment.change_ids.iter().any(|id| id == root_change)),
        _ => None,
    });
    for action in &plan.actions {
        match action {
            LandAction::MarkReadyPr { bookmark, .. } => {
                touches.entry(bookmark).or_default().ready = true
            }
            LandAction::MergePr {
                bookmark,
                method,
                with,
                number,
                ..
            } => {
                for lower in with {
                    touches.entry(&lower.bookmark).or_default().lands_with =
                        Some((*number, *method));
                }
                touches.entry(bookmark).or_default().merge =
                    Some((*method, with.iter().map(|lower| lower.number).collect()));
            }
            LandAction::EnableAutoMerge {
                bookmark, method, ..
            } => touches.entry(bookmark).or_default().auto_merge = Some(*method),
            LandAction::EnqueuePr {
                bookmark, method, ..
            } => touches.entry(bookmark).or_default().queue = Some(*method),
            LandAction::AwaitRestack { bookmark, .. } => {
                touches.entry(bookmark).or_default().restack = true
            }
            LandAction::PushStack { bookmarks } => {
                for bookmark in bookmarks {
                    touches.entry(bookmark).or_default().push = true;
                }
            }
            LandAction::RetargetPr {
                bookmark, to_base, ..
            } => touches.entry(bookmark).or_default().retarget = Some(to_base.clone()),
            LandAction::CheckLanded { bookmark, .. }
            | LandAction::CleanupBookmark { bookmark, .. }
            | LandAction::AbandonLanded { bookmark, .. } => {
                touches.entry(bookmark).or_default().tidy = true
            }
            LandAction::FetchRemote { .. }
            | LandAction::RebaseOntoTrunk { .. }
            | LandAction::RetargetOther { .. } => {}
        }
    }
    if let Some(from) = rebased_from {
        for segment in &plan.segments[from..] {
            if !matches!(segment.status, LandSegmentStatus::Merged { .. }) {
                touches.entry(&segment.bookmark).or_default().rebase = true;
            }
        }
    }
    let blocked = plan.blockers.iter().any(|blocker| !blocker.wait);
    let mut notes = HashMap::new();
    let mut below: Option<u64> = None;
    for segment in &plan.segments {
        let touch = touches
            .remove(segment.bookmark.as_str())
            .unwrap_or_default();
        let ready = touch.ready.then_some("marked ready");
        let with_ready = |word: String| match ready {
            Some(ready) => format!("{ready}, {word}"),
            None => word,
        };
        let number = segment.pr.as_ref().map(|pr| pr.number);
        let made = if let LandSegmentStatus::Merged { .. } = segment.status {
            note(
                NoteKind::Landed,
                "Landed",
                touch.tidy.then(|| "tidied up here".to_owned()),
            )
        } else if let Some((method, with)) = &touch.merge {
            let detail = if with.is_empty() {
                method.label().to_owned()
            } else {
                format!("{}, with {}", method.label(), numbers(with))
            };
            note(NoteKind::Lands, "Merges now", Some(with_ready(detail)))
        } else if let Some((top, method)) = touch.lands_with {
            note(
                NoteKind::Lands,
                "Merges now",
                Some(with_ready(format!("{}, with #{top}", method.label()))),
            )
        } else if let Some(method) = touch.auto_merge {
            note(
                NoteKind::Lands,
                "Auto-merge",
                Some(with_ready(format!("{} when ready", method.label()))),
            )
        } else if let Some(method) = touch.queue {
            note(
                NoteKind::Lands,
                "Joins the queue",
                Some(with_ready(format!("{} by the queue", method.label()))),
            )
        } else if touch.restack {
            note(
                NoteKind::Moves,
                "GitHub restacks it",
                Some("Jiji waits for it".to_owned()),
            )
        } else if touch.rebase || touch.retarget.is_some() || touch.push {
            let mut done: Vec<String> = Vec::new();
            if touch.push {
                done.push("pushed".to_owned());
            }
            if let Some(base) = &touch.retarget {
                done.push(format!("retargeted to {base}"));
            }
            let text = if touch.rebase {
                format!("Rebases onto {}", plan.base_branch)
            } else if let Some(base) = &touch.retarget {
                done.retain(|word| !word.starts_with("retargeted"));
                format!("Retargets to {base}")
            } else {
                done.clear();
                "Pushed".to_owned()
            };
            note(
                NoteKind::Moves,
                text,
                (!done.is_empty()).then(|| done.join(", ")),
            )
        } else {
            match segment.status {
                LandSegmentStatus::Waiting if blocked => note(NoteKind::Blocked, "Held", None),
                LandSegmentStatus::Waiting => note(NoteKind::Waits, "Waiting", None),
                LandSegmentStatus::Landing => note(NoteKind::Lands, "Lands this round", None),
                _ if segment.pr.is_none() => note(NoteKind::Blocked, "Not published", None),
                _ => note(
                    NoteKind::Queued,
                    match below {
                        Some(number) => format!("After #{number}"),
                        None => "Later".to_owned(),
                    },
                    None,
                ),
            }
        };
        notes.insert(segment.bookmark.clone(), made);
        if !matches!(segment.status, LandSegmentStatus::Merged { .. }) {
            below = number.or(below);
        }
    }
    notes
}

/// What publishing does to one segment, keyed by bookmark.
pub fn publish_notes(plan: &SubmitPlan) -> HashMap<String, Note> {
    #[derive(Default)]
    struct Touch {
        name: bool,
        push: Option<bool>,
        open: Option<bool>,
        retarget: Option<String>,
        text: bool,
    }
    let mut touches: HashMap<&str, Touch> = HashMap::new();
    for action in &plan.actions {
        match action {
            SubmitAction::CreateBookmark { bookmark, .. } => {
                touches.entry(bookmark).or_default().name = true
            }
            SubmitAction::Push { bookmark, create } => {
                touches.entry(bookmark).or_default().push = Some(*create)
            }
            SubmitAction::CreatePr {
                bookmark, draft, ..
            } => touches.entry(bookmark).or_default().open = Some(*draft),
            SubmitAction::RetargetPr {
                bookmark, to_base, ..
            } => touches.entry(bookmark).or_default().retarget = Some(to_base.clone()),
            SubmitAction::UpdatePrText { bookmark, seed, .. } if !seed => {
                touches.entry(bookmark).or_default().text = true
            }
            _ => {}
        }
    }
    let mut notes = HashMap::new();
    for segment in &plan.segments {
        let Some(touch) = touches.remove(segment.bookmark.as_str()) else {
            notes.insert(
                segment.bookmark.clone(),
                note(NoteKind::Settled, "Up to date", None),
            );
            continue;
        };
        let mut rest: Vec<String> = Vec::new();
        if touch.name {
            rest.push("branch named".to_owned());
        }
        let text = if let Some(draft) = touch.open {
            if touch.push.is_some() {
                rest.push("pushed".to_owned());
            }
            if draft {
                "Opens a draft"
            } else {
                "Opens a pull request"
            }
            .to_owned()
        } else if let Some(create) = touch.push {
            if create {
                rest.push("new branch".to_owned());
            }
            "Pushes".to_owned()
        } else if let Some(base) = &touch.retarget {
            format!("Retargets to {base}")
        } else if touch.text {
            "Updates its text".to_owned()
        } else {
            "Branch named".to_owned()
        };
        if touch.open.is_none() && touch.push.is_some() {
            if let Some(base) = &touch.retarget {
                rest.push(format!("retargeted to {base}"));
            }
        }
        if touch.text && !text.starts_with("Updates") {
            rest.push("text updated".to_owned());
        }
        rest.retain(|word| !text.to_lowercase().starts_with(word.as_str()));
        notes.insert(
            segment.bookmark.clone(),
            note(
                NoteKind::Publishes,
                text,
                (!rest.is_empty()).then(|| rest.join(", ")),
            ),
        );
    }
    notes
}

/// What an auto-land job is doing to each segment, keyed by bookmark,
/// read off the segments its record keeps: the one it watches, the ones
/// landed, the ones after.
pub fn job_notes(segments: &[LandSegment]) -> HashMap<String, Note> {
    let mut notes = HashMap::new();
    let mut below: Option<u64> = None;
    for segment in segments {
        let number = segment.pr.as_ref().map(|pr| pr.number);
        let made = match segment.status {
            LandSegmentStatus::Merged { .. } => note(NoteKind::Landed, "Landed", None),
            LandSegmentStatus::Landing | LandSegmentStatus::Waiting => note(
                NoteKind::Lands,
                "Auto-landing",
                Some("watched until it lands".to_owned()),
            ),
            LandSegmentStatus::Stacked => note(
                NoteKind::Queued,
                match below {
                    Some(number) => format!("After #{number}"),
                    None => "Later".to_owned(),
                },
                None,
            ),
        };
        notes.insert(segment.bookmark.clone(), made);
        if !matches!(segment.status, LandSegmentStatus::Merged { .. }) {
            below = number.or(below);
        }
    }
    notes
}

/// What shipping does to each of the stack's branches, keyed by bookmark:
/// all of it goes onto trunk in one push.
pub fn ship_notes<'a>(
    plan: &ShipPlan,
    bookmarks: impl IntoIterator<Item = &'a str>,
) -> HashMap<String, Note> {
    let mut notes = HashMap::new();
    for bookmark in bookmarks {
        let mut done: Vec<String> = Vec::new();
        for action in &plan.actions {
            match action {
                ShipAction::PushBranches { bookmarks, .. }
                    if bookmarks.iter().any(|name| name == bookmark) =>
                {
                    done.push("pushed".to_owned());
                }
                ShipAction::RetargetPr {
                    bookmark: name,
                    to_base,
                    ..
                } if name == bookmark => done.push(format!("retargeted to {to_base}")),
                _ => {}
            }
        }
        let made = if plan.actions.is_empty() {
            note(NoteKind::Settled, "On trunk", None)
        } else {
            note(
                NoteKind::Lands,
                format!("Ships to {}", plan.trunk_bookmark),
                (!done.is_empty()).then(|| done.join(", ")),
            )
        };
        notes.insert(bookmark.to_owned(), made);
    }
    notes
}

/// A blocker or a note as a sentence: capitalized, with its stop.
pub fn sentence(text: &str) -> String {
    let mut out = text.trim().to_owned();
    if let Some(first) = out.get(..1) {
        if first.chars().all(|c| c.is_ascii_lowercase()) {
            let upper = first.to_ascii_uppercase();
            out.replace_range(..1, &upper);
        }
    }
    if !out.is_empty() && !out.ends_with(['.', '!', '?', '…', ')']) {
        out.push('.');
    }
    out
}

/// "#12, #13 and #14".
pub fn numbers(numbers: &[u64]) -> String {
    let listed: Vec<String> = numbers.iter().map(|n| format!("#{n}")).collect();
    match listed.as_slice() {
        [] => String::new(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    }
}

/// How a merge method starts a sentence.
fn method_verb(method: MergeMethod) -> &'static str {
    match method {
        MergeMethod::Squash => "Squash-merge",
        MergeMethod::Rebase => "Rebase-merge",
        MergeMethod::Merge => "Merge",
    }
}

/// Where a land plan leaves the stack: the verdict's state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The round can run now.
    Ready,
    /// The round hands the next pull request to GitHub's auto-merge,
    /// which merges it once its checks and reviews pass.
    Handoff,
    /// Only GitHub is left to act: checks running, a review pending.
    Waiting,
    /// Someone has to act first.
    Blocked,
    /// GitHub is driving: auto-merge armed, or in the merge queue.
    Driving,
    /// Nothing is left to land.
    Landed,
}

impl Standing {
    pub fn tone(self) -> Option<Tone> {
        match self {
            Standing::Ready | Standing::Landed => Some(Tone::Ok),
            Standing::Handoff | Standing::Waiting => Some(Tone::Warn),
            Standing::Blocked => Some(Tone::Danger),
            Standing::Driving => None,
        }
    }
}

pub fn land_standing(plan: &LandPlan) -> Standing {
    if plan.blockers.iter().any(|blocker| !blocker.wait) {
        Standing::Blocked
    } else if !plan.blockers.is_empty() {
        Standing::Waiting
    } else if !plan.actions.is_empty() {
        // Merging nothing itself, the round only arms auto-merge: what is
        // left is GitHub's wait.
        let merges = plan.actions.iter().any(|action| {
            matches!(
                action,
                LandAction::MergePr { .. } | LandAction::EnqueuePr { .. }
            )
        });
        let hands_off = plan
            .actions
            .iter()
            .any(|action| matches!(action, LandAction::EnableAutoMerge { .. }));
        let reconciles = plan
            .segments
            .iter()
            .any(|segment| matches!(segment.status, LandSegmentStatus::Merged { .. }));
        if hands_off && !merges && !reconciles {
            Standing::Handoff
        } else {
            Standing::Ready
        }
    } else if plan
        .segments
        .iter()
        .all(|segment| matches!(segment.status, LandSegmentStatus::Merged { .. }))
    {
        Standing::Landed
    } else {
        Standing::Driving
    }
}

/// The verdict's title for a land plan.
pub fn land_title(standing: Standing) -> &'static str {
    match standing {
        Standing::Ready => "Ready to land",
        Standing::Handoff | Standing::Waiting => "Waiting on GitHub",
        Standing::Blocked => "Not ready to land",
        Standing::Driving => "GitHub is landing it",
        Standing::Landed => "Landed",
    }
}

/// The sentence under the verdict: what this round does, in one breath.
pub fn land_lede(plan: &LandPlan, standing: Standing) -> String {
    let next_above = |number: u64| {
        let at = plan
            .segments
            .iter()
            .position(|segment| segment.pr.as_ref().is_some_and(|pr| pr.number == number))?;
        plan.segments[at + 1..]
            .iter()
            .find_map(|segment| segment.pr.as_ref().map(|pr| pr.number))
    };
    let follows = |number: u64| match next_above(number) {
        Some(next) => format!(" #{next} follows on the next round."),
        None => String::new(),
    };
    match standing {
        Standing::Blocked => {
            let count = plan.blockers.iter().filter(|blocker| !blocker.wait).count();
            format!(
                "{} in the way. Land stays off until {} fixed.",
                if count == 1 {
                    "One thing stands".to_owned()
                } else {
                    format!("{count} things stand")
                },
                if count == 1 { "it is" } else { "they are" }
            )
        }
        Standing::Waiting => "Nothing for you to do: auto-land watches GitHub and lands each pull \
                              request as it clears."
            .to_owned(),
        Standing::Driving => plan
            .warnings
            .first()
            .cloned()
            .unwrap_or_else(|| "GitHub's own automation has it from here.".to_owned()),
        Standing::Landed => format!(
            "Every pull request of this stack is on {}.",
            plan.base_branch
        ),
        Standing::Ready | Standing::Handoff => {
            // A merge can hand the next pull request to auto-merge once it
            // is rebased: GitHub lands that one when its checks pass.
            let chained = |merged: u64| {
                plan.actions.iter().find_map(|action| match action {
                    LandAction::EnableAutoMerge { number, .. } if *number != merged => {
                        Some(*number)
                    }
                    _ => None,
                })
            };
            for action in &plan.actions {
                match action {
                    LandAction::MergePr {
                        number,
                        method,
                        with,
                        ..
                    } if !with.is_empty() => {
                        let mut all: Vec<u64> = with.iter().map(|lower| lower.number).collect();
                        all.push(*number);
                        return format!(
                            "{} {} into {} together, in one request.{}",
                            method_verb(*method),
                            numbers(&all),
                            plan.base_branch,
                            follows(*number)
                        );
                    }
                    LandAction::MergePr { number, method, .. } => {
                        let after = match chained(*number) {
                            Some(next) => format!(
                                " Then #{next} goes to GitHub's auto-merge, to land once its \
                                 checks pass again."
                            ),
                            None => follows(*number),
                        };
                        return format!(
                            "{} #{number} into {} now.{}",
                            method_verb(*method),
                            plan.base_branch,
                            if after.is_empty() {
                                " Then the stack is tidied up here.".to_owned()
                            } else {
                                after
                            }
                        );
                    }
                    LandAction::EnableAutoMerge { number, .. } => {
                        return format!(
                            "Hand #{number} to GitHub's auto-merge, which merges it as soon as \
                             its checks and reviews pass, or let auto-land watch the whole stack."
                        )
                    }
                    LandAction::EnqueuePr { number, .. } => {
                        return format!(
                            "Add #{number} to {}'s merge queue; GitHub merges it from there.",
                            plan.base_branch
                        )
                    }
                    _ => {}
                }
            }
            let landed: Vec<u64> = plan
                .segments
                .iter()
                .filter_map(|segment| match segment.status {
                    LandSegmentStatus::Merged { number, .. } => Some(number),
                    _ => None,
                })
                .collect();
            format!(
                "{} landed on GitHub. This round brings the stack here up to date.",
                if landed.is_empty() {
                    "The stack".to_owned()
                } else {
                    numbers(&landed)
                }
            )
        }
    }
}

/// How far the stack has landed: merged pull requests, and all of them.
pub fn landed_of(segments: &[LandSegment]) -> (usize, usize) {
    let merged = segments
        .iter()
        .filter(|segment| matches!(segment.status, LandSegmentStatus::Merged { .. }))
        .count();
    (merged, segments.len())
}

/// The verdict's title for a publish plan.
pub fn publish_title(plan: &SubmitPlan, published: bool) -> &'static str {
    if !plan.blockers.is_empty() {
        "Not ready to publish"
    } else if plan.actions.is_empty() {
        "Up to date"
    } else if published {
        "Updates to publish"
    } else {
        "Ready to publish"
    }
}

/// What a publish will do, in one sentence.
pub fn publish_lede(plan: &SubmitPlan) -> String {
    if !plan.blockers.is_empty() {
        return "Publishing stays off until what is below is fixed.".to_owned();
    }
    let mut pushes = 0;
    let mut opens = 0;
    let mut retargets = 0;
    let mut texts = 0;
    let mut comments = 0;
    let mut link = false;
    for action in &plan.actions {
        match action {
            SubmitAction::Push { .. } => pushes += 1,
            SubmitAction::CreatePr { .. } => opens += 1,
            SubmitAction::RetargetPr { .. } => retargets += 1,
            SubmitAction::UpdatePrText { seed: false, .. } => texts += 1,
            SubmitAction::LinkStack { .. } => link = true,
            SubmitAction::SyncStackComment { .. } => comments += 1,
            _ => {}
        }
    }
    if plan.actions.is_empty() {
        return "Your stack and GitHub match: nothing to push.".to_owned();
    }
    let mut parts: Vec<String> = Vec::new();
    if pushes > 0 {
        parts.push(format!(
            "push {pushes} {}",
            if pushes == 1 { "branch" } else { "branches" }
        ));
    }
    if opens > 0 {
        parts.push(format!("open {}", counted(opens, "pull request")));
    }
    if retargets > 0 {
        parts.push(format!("retarget {retargets}"));
    }
    if texts > 0 {
        parts.push(format!("refresh the text of {texts}"));
    }
    if link {
        parts.push("link them as a GitHub stack".to_owned());
    }
    if comments > 0 {
        parts.push(format!(
            "post the stack comment on {}",
            counted(comments, "pull request")
        ));
    }
    let joined = match parts.as_slice() {
        [] => "bring GitHub up to date".to_owned(),
        [one] => one.clone(),
        [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
    };
    let mut sentence = joined;
    if let Some(first) = sentence.get_mut(..1) {
        first.make_ascii_uppercase();
    }
    format!("{sentence}.")
}

/// What a ship will do, in one sentence.
pub fn ship_lede(plan: &ShipPlan) -> String {
    if !plan.blockers.is_empty() {
        return "Shipping stays off until what is below is fixed.".to_owned();
    }
    if plan.actions.is_empty() {
        return "Already on trunk.".to_owned();
    }
    let rebase = plan
        .actions
        .iter()
        .any(|action| matches!(action, ShipAction::RebaseOntoTrunk { .. }));
    format!(
        "Move {} to this stack's head and push it to {}{}, skipping pull request review.",
        plan.trunk_bookmark,
        plan.remote,
        if rebase {
            ", after rebasing onto the fetched trunk"
        } else {
            ""
        }
    )
}

/// A count of steps, for a plan's step list heading.
pub fn steps_label(count: usize) -> String {
    format!("{count} step{}", plural_s(count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiji_forge::{LandBlocker, LandOptions, LandsWith, PrState};

    fn pr(number: u64) -> PrSummary {
        PrSummary {
            number,
            title: format!("PR {number}"),
            url: String::new(),
            state: PrState::Open,
            is_draft: false,
            head_branch: format!("b{number}"),
            head_commit: "c".into(),
            head_owner: None,
            base_branch: "main".into(),
            body: None,
            review: ReviewDecision::Approved,
            checks: ChecksRollup::Passing,
            merge_commit: None,
            stack: None,
            author: None,
        }
    }

    fn segment(bookmark: &str, number: u64, status: LandSegmentStatus) -> LandSegment {
        LandSegment {
            bookmark: bookmark.into(),
            change_ids: vec![format!("{bookmark}-change")],
            pr: Some(pr(number)),
            status,
        }
    }

    fn plan(segments: Vec<LandSegment>, actions: Vec<LandAction>) -> LandPlan {
        LandPlan {
            head_bookmark: segments.last().unwrap().bookmark.clone(),
            remote: "origin".into(),
            base_branch: "main".into(),
            options: LandOptions::default(),
            segments,
            actions,
            blockers: Vec::new(),
            warnings: Vec::new(),
        }
    }

    fn merge(number: u64, bookmark: &str, with: Vec<LandsWith>) -> LandAction {
        LandAction::MergePr {
            number,
            bookmark: bookmark.into(),
            method: MergeMethod::Squash,
            expected_head: "c".into(),
            commit_title: None,
            commit_message: None,
            with,
            stack: None,
        }
    }

    fn bookmark(name: &str, sync: SyncState) -> BookmarkState {
        BookmarkState {
            name: name.into(),
            target: "x".into(),
            remote: Some("origin".into()),
            sync,
            is_trunk: false,
            is_local: true,
            tracked: true,
            is_merged: false,
            target_description: String::new(),
            target_author: String::new(),
            target_timestamp: String::new(),
            remote_has_unmerged: false,
        }
    }

    #[test]
    fn a_round_that_merges_the_bottom_says_so_on_each_row() {
        let plan = plan(
            vec![
                segment("a", 41, LandSegmentStatus::Landing),
                segment("b", 42, LandSegmentStatus::Stacked),
                segment("c", 43, LandSegmentStatus::Stacked),
            ],
            vec![merge(41, "a", Vec::new())],
        );
        let notes = land_notes(&plan);
        assert_eq!(notes["a"].text, "Merges now");
        assert_eq!(notes["a"].detail.as_deref(), Some("squash"));
        assert_eq!(notes["b"].text, "After #41");
        assert_eq!(notes["c"].text, "After #42");
        assert_eq!(land_standing(&plan), Standing::Ready);
        assert_eq!(
            land_lede(&plan, Standing::Ready),
            "Squash-merge #41 into main now. #42 follows on the next round."
        );
    }

    #[test]
    fn a_github_stack_lands_its_ready_pull_requests_together() {
        let with = vec![LandsWith {
            number: 41,
            bookmark: "a".into(),
            expected_head: "c".into(),
        }];
        let plan = plan(
            vec![
                segment("a", 41, LandSegmentStatus::Landing),
                segment("b", 42, LandSegmentStatus::Landing),
            ],
            vec![merge(42, "b", with)],
        );
        let notes = land_notes(&plan);
        assert_eq!(notes["a"].detail.as_deref(), Some("squash, with #42"));
        assert_eq!(notes["b"].detail.as_deref(), Some("squash, with #41"));
        assert_eq!(
            land_lede(&plan, Standing::Ready),
            "Squash-merge #41 and #42 into main together, in one request."
        );
    }

    #[test]
    fn a_reconcile_round_tidies_the_landed_and_moves_the_rest() {
        let plan = plan(
            vec![
                segment(
                    "a",
                    41,
                    LandSegmentStatus::Merged {
                        number: 41,
                        url: String::new(),
                    },
                ),
                segment("b", 42, LandSegmentStatus::Stacked),
            ],
            vec![
                LandAction::CheckLanded {
                    number: 41,
                    bookmark: "a".into(),
                    bottom_commit: "x".into(),
                    top_commit: "y".into(),
                },
                LandAction::RebaseOntoTrunk {
                    root_change: "b-change".into(),
                    moves: 1,
                    off: Vec::new(),
                },
                LandAction::PushStack {
                    bookmarks: vec!["b".into()],
                },
                LandAction::RetargetPr {
                    number: 42,
                    bookmark: "b".into(),
                    to_base: "main".into(),
                },
                LandAction::CleanupBookmark {
                    bookmark: "a".into(),
                    commit: "y".into(),
                },
            ],
        );
        let notes = land_notes(&plan);
        assert_eq!(notes["a"].kind, NoteKind::Landed);
        assert_eq!(notes["a"].detail.as_deref(), Some("tidied up here"));
        assert_eq!(notes["b"].text, "Rebases onto main");
        assert_eq!(
            notes["b"].detail.as_deref(),
            Some("pushed, retargeted to main")
        );
        assert_eq!(
            land_lede(&plan, Standing::Ready),
            "#41 landed on GitHub. This round brings the stack here up to date."
        );
        assert_eq!(landed_of(&plan.segments), (1, 2));
    }

    #[test]
    fn blockers_decide_between_waiting_and_needing_someone() {
        let mut waiting = plan(
            vec![segment("a", 41, LandSegmentStatus::Waiting)],
            Vec::new(),
        );
        waiting.blockers.push(LandBlocker {
            message: "#41's checks are still running".into(),
            wait: true,
            fetch: false,
        });
        assert_eq!(land_standing(&waiting), Standing::Waiting);
        assert_eq!(land_notes(&waiting)["a"].kind, NoteKind::Waits);

        let mut blocked = waiting.clone();
        blocked.blockers.push(LandBlocker {
            message: "#41's checks are failing".into(),
            wait: false,
            fetch: false,
        });
        assert_eq!(land_standing(&blocked), Standing::Blocked);
        assert_eq!(land_notes(&blocked)["a"].kind, NoteKind::Blocked);
        assert_eq!(
            land_lede(&blocked, Standing::Blocked),
            "One thing stands in the way. Land stays off until it is fixed."
        );
    }

    #[test]
    fn gates_read_the_branch_the_checks_and_the_review() {
        let states = [
            bookmark("a", SyncState::Synced),
            bookmark("b", SyncState::Ahead),
        ];
        assert_eq!(sync_gate(Some("a"), &states, true).light, Light::Pass);
        assert_eq!(sync_gate(Some("b"), &states, true).word, "Ahead");
        assert_eq!(sync_gate(None, &states, false).light, Light::Off);
        assert!(needs_publish([Some("a"), Some("b")], &states));
        assert!(!needs_publish([Some("a")], &states));

        let mut pending = pr(41);
        pending.checks = ChecksRollup::Pending;
        pending.review = ReviewDecision::ChangesRequested;
        assert_eq!(checks_gate(Some(&pending)).light, Light::Wait);
        assert_eq!(review_gate(Some(&pending)).light, Light::Fail);
        assert_eq!(checks_gate(None).light, Light::Off);
    }

    #[test]
    fn notes_read_as_sentences_and_jobs_say_what_they_watch() {
        assert_eq!(
            sentence("changes were requested on #41"),
            "Changes were requested on #41."
        );
        assert_eq!(sentence("Already one."), "Already one.");
        let notes = job_notes(&[
            segment("a", 41, LandSegmentStatus::Waiting),
            segment("b", 42, LandSegmentStatus::Stacked),
        ]);
        assert_eq!(notes["a"].text, "Auto-landing");
        assert_eq!(notes["b"].text, "After #41");
    }

    #[test]
    fn publish_notes_name_what_each_branch_gets() {
        use jiji_forge::{SubmitOptions, SubmitSegment};
        let seg = |bookmark: &str| SubmitSegment {
            bookmark: bookmark.into(),
            base: "main".into(),
            change_ids: Vec::new(),
            title: String::new(),
            pr: None,
            taken_over: None,
        };
        let plan = SubmitPlan {
            head_bookmark: "b".into(),
            remote: "origin".into(),
            base_branch: "main".into(),
            options: SubmitOptions::default(),
            segments: vec![seg("a"), seg("b"), seg("c")],
            actions: vec![
                SubmitAction::Push {
                    bookmark: "a".into(),
                    create: false,
                },
                SubmitAction::Push {
                    bookmark: "b".into(),
                    create: true,
                },
                SubmitAction::CreatePr {
                    bookmark: "b".into(),
                    base: "a".into(),
                    title: "t".into(),
                    body: String::new(),
                    draft: false,
                },
            ],
            blockers: Vec::new(),
            warnings: Vec::new(),
            stack_comment_preview: None,
            pr_template_path: None,
        };
        let notes = publish_notes(&plan);
        assert_eq!(notes["a"].text, "Pushes");
        assert_eq!(notes["b"].text, "Opens a pull request");
        assert_eq!(notes["b"].detail.as_deref(), Some("pushed"));
        assert_eq!(notes["c"].kind, NoteKind::Settled);
        assert_eq!(
            publish_lede(&plan),
            "Push 2 branches and open 1 pull request."
        );
    }
}
