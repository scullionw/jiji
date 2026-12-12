//! The land engine: recognize what already merged, merge the bottom PR
//! when it is ready, then reconcile the local stack — jjpr's bottom-up
//! merge → fetch → reconcile loop as an explicit plan → confirm → execute
//! flow.
//!
//! The shape mirrors [`crate::submit`]: `plan_land` derives everything the
//! run will do before anything runs — the merge (or the hand-off to
//! GitHub's own automation), the fetch that brings the new trunk home, the
//! descendant rebases, the batched push of the rebased stack, the base
//! retarget of the next PR, and the cleanup of the landed bookmark and its
//! now-redundant local changes. `execute_land` walks that plan, re-checking
//! GitHub just-in-time before the merge and adapting the cleanup steps to
//! what the refreshed snapshot actually shows (GitHub may have deleted the
//! branch on merge; a merge-commit landing turns the local changes into
//! trunk ancestry that must not be abandoned).
//!
//! Landing is deliberately one merge round per run: after the bottom PR
//! merges and the stack above rebases, the next PR's checks are freshly
//! re-running, so a second merge in the same run would almost always be
//! against stale CI. Re-running Land *is* the continue flow — the same
//! idempotence rule as re-running submit — and [`crate::autoland`] is that
//! re-run automated. Where the repo offers landing automation (auto-merge,
//! a merge queue), the plan prefers enabling and supervising it over
//! driving the merge locally.
//!
//! The user steers a run through [`LandOptions`]: a merge method to
//! insist on (the default picks squash, then rebase, then a merge
//! commit, from what the repo allows) and a bypass switch that merges
//! right through waits and soft blockers — pending or failing checks, a
//! required review, requested changes, the merge queue — which GitHub
//! honors only when the token's user may bypass the branch's
//! protections. A draft candidate no longer blocks: the plan marks it
//! ready for review as its own confirmable step. After a merge
//! reconciles, the plan arms auto-merge on the next PR up (one level
//! only — higher PRs still point at branches about to be rewritten), so
//! GitHub continues the stack while the checks re-run.
//!
//! Nothing is taken on GitHub's word that a merge landed. GitHub marks a
//! pull request merged whenever its head turns up inside its base branch,
//! whatever that branch is, so "merged" can mean "pushed under another
//! branch of the same stack" or "merged into the branch below"; and a
//! branch name can have had an earlier pull request. So before a run
//! rebases, pushes, deletes or abandons anything on the strength of a
//! merge, it asks the repository ([`LandVcs::landed`]): is the commit
//! GitHub names for that merge part of trunk here, and does it hold the
//! segment's changes as they are here? A no stops the run at that step
//! with the reason, and the plan says the same before anything runs when
//! the repository already knows the answer.
//!
//! A stack GitHub itself knows as one (its stacked pull requests, linked
//! by [`crate::submit`] or by anyone on github.com) lands through the
//! asynchronous merge endpoint, the only one GitHub accepts for it.
//! There a merge takes every open pull request below the one asked for
//! in the same request, all or none, so a round on such a stack merges
//! every pull request that is ready from the bottom up in one go, and
//! GitHub rebases and pushes what is left. The reconcile is the same one:
//! its rebase and push find nothing to do when GitHub got there first.
//! Jiji merges a stack like that itself and never hands it to GitHub's
//! auto-merge, so waits are reported as waits and [`crate::autoland`] is
//! what sits through them.
//!
//! Deliberately deferred: merge-queue supervision (enqueue is
//! fire-and-report), and stack-comment fossilization during land (the
//! next submit heals comments).

use crate::pr::number_list;
use jiji_core::snapshot::{
    GraphNode, LandedCheck, RepoSnapshot, SyncState, TipCheck,
};
use jiji_core::BackendError;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::error::ForgeError;
use crate::github::{AsyncMerge, Restack};
use crate::pr::{
    parse_graphql_seat, ChecksRollup, PrState, PrSummary, RepoPrState, ReviewDecision, StackSeat,
};
use crate::remote::ForgeRepo;
use crate::stacks::{stack_segments, RawSegment};
use crate::submit::{remote_holding_unmerged, SubmitStepStatus};

/// How a PR merges into its base. GitHub's three; when several are allowed
/// the plan prefers squash (jjpr's default and the stacked-PR convention),
/// then rebase, then a merge commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum MergeMethod {
    Squash,
    Rebase,
    Merge,
}

impl MergeMethod {
    pub fn rest_name(self) -> &'static str {
        match self {
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
            MergeMethod::Merge => "merge",
        }
    }

    pub fn graphql_name(self) -> &'static str {
        match self {
            MergeMethod::Squash => "SQUASH",
            MergeMethod::Rebase => "REBASE",
            MergeMethod::Merge => "MERGE",
        }
    }

    /// How the method reads in a sentence.
    pub fn label(self) -> &'static str {
        match self {
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
            MergeMethod::Merge => "merge-commit",
        }
    }
}

fn default_merge_method() -> MergeMethod {
    MergeMethod::Squash
}

/// How the user asked this land to run. `method` insists on one of
/// GitHub's merge methods (`None` picks squash, then rebase, then a merge
/// commit, from what the repo allows). `bypass` merges right through
/// waits and soft blockers — pending or failing checks, a required
/// review, requested changes, the merge queue — which GitHub honors only
/// when the token's user may bypass the branch's protections; hard
/// impossibilities (a closed PR, merge conflicts, a wrong base) still
/// block. The options ride on the plan and on an auto-land job's record,
/// so every re-derivation and just-in-time re-check judges by the same
/// rules the user confirmed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandOptions {
    #[serde(default)]
    pub method: Option<MergeMethod>,
    #[serde(default)]
    pub bypass: bool,
}

/// GitHub's `mergeStateStatus` — the merge button's own state, which is
/// the only rollup that distinguishes *required* conditions from optional
/// ones. `Unknown` also stands in for answers that omit the field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MergeStateStatus {
    Clean,
    /// Mergeable with non-required checks failing.
    Unstable,
    HasHooks,
    Behind,
    Blocked,
    Dirty,
    Draft,
    #[default]
    Unknown,
}

impl MergeStateStatus {
    /// GitHub would merge this PR right now: every *required* condition
    /// is met, whatever optional checks are doing.
    pub fn merges_now(self) -> bool {
        matches!(
            self,
            MergeStateStatus::Clean | MergeStateStatus::Unstable | MergeStateStatus::HasHooks
        )
    }
}

/// GitHub's per-PR mergeability: whether the PR applies cleanly to its
/// base. `Unknown` means GitHub is still computing it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mergeable {
    Mergeable,
    Conflicting,
    Unknown,
}

/// One PR's land readiness plus the repo's landing capabilities — the
/// answer to [`crate::github::GitHubClient::pr_land_state`], asked for the
/// landing candidate only (mergeability is computed lazily by GitHub).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrLandState {
    /// GraphQL node id — what the auto-merge and enqueue mutations take.
    pub node_id: String,
    pub state: PrState,
    pub is_draft: bool,
    pub mergeable: Mergeable,
    /// The merge button's own state — how required-vs-optional checks are
    /// told apart (the checks rollup counts every check).
    pub merge_state: MergeStateStatus,
    pub review: ReviewDecision,
    pub checks: ChecksRollup,
    pub base_branch: String,
    pub head_commit: String,
    /// The commit GitHub recorded as the merge, once merged. See
    /// [`PrSummary::merge_commit`] for what it can be.
    pub merge_commit: Option<String>,
    /// The PR's seat in a GitHub stack right now. Read fresh because
    /// anyone can link or dissolve a stack on github.com at any moment,
    /// and it decides which merge endpoint GitHub accepts.
    pub stack: Option<StackSeat>,
    /// Auto-merge is already enabled on this PR.
    pub auto_merge_enabled: bool,
    pub in_merge_queue: bool,
    /// The repo allows enabling auto-merge at all.
    pub auto_merge_allowed: bool,
    /// The queried base branch is protected by a merge queue.
    pub queue_on_base: bool,
    /// The merge method owned by that queue's configuration. Unlike a
    /// direct or auto-merge landing, enqueueing cannot override it.
    pub queue_method: Option<MergeMethod>,
    pub allows_squash: bool,
    pub allows_merge: bool,
    pub allows_rebase: bool,
}

impl PrLandState {
    /// The branch this PR lands on; see [`PrSummary::landing_branch`].
    pub fn landing_branch(&self) -> &str {
        self.stack
            .as_ref()
            .map_or(self.base_branch.as_str(), |seat| seat.base.as_str())
    }

    /// The branch a merged PR's commits went into; see
    /// [`PrSummary::merged_into`].
    pub fn merged_into(&self) -> &str {
        if self.merge_commit.as_deref() == Some(self.head_commit.as_str()) {
            &self.base_branch
        } else {
            self.landing_branch()
        }
    }
}

/// Reshape the [`crate::github::PR_LAND_QUERY`] answer.
pub fn parse_pr_land_state(data: &Value, number: u64) -> Result<PrLandState, ForgeError> {
    let malformed = |what: &str| ForgeError::Api(format!("unexpected GitHub answer: {what}"));
    let repository = data
        .get("repository")
        .filter(|v| !v.is_null())
        .ok_or_else(|| {
            ForgeError::NotFound("the repository is not visible to this token".to_owned())
        })?;
    let pr = repository
        .get("pullRequest")
        .filter(|v| !v.is_null())
        .ok_or_else(|| ForgeError::NotFound(format!("pull request #{number} was not found")))?;
    let state = match pr["state"].as_str() {
        Some("OPEN") => PrState::Open,
        Some("MERGED") => PrState::Merged,
        Some("CLOSED") => PrState::Closed,
        other => {
            return Err(malformed(&format!(
                "pull request #{number} has unexpected state {other:?}"
            )))
        }
    };
    let mergeable = match pr["mergeable"].as_str() {
        Some("MERGEABLE") => Mergeable::Mergeable,
        Some("CONFLICTING") => Mergeable::Conflicting,
        _ => Mergeable::Unknown,
    };
    let merge_state = match pr["mergeStateStatus"].as_str() {
        Some("CLEAN") => MergeStateStatus::Clean,
        Some("UNSTABLE") => MergeStateStatus::Unstable,
        Some("HAS_HOOKS") => MergeStateStatus::HasHooks,
        Some("BEHIND") => MergeStateStatus::Behind,
        Some("BLOCKED") => MergeStateStatus::Blocked,
        Some("DIRTY") => MergeStateStatus::Dirty,
        Some("DRAFT") => MergeStateStatus::Draft,
        _ => MergeStateStatus::Unknown,
    };
    let review = match pr["reviewDecision"].as_str() {
        Some("APPROVED") => ReviewDecision::Approved,
        Some("CHANGES_REQUESTED") => ReviewDecision::ChangesRequested,
        Some("REVIEW_REQUIRED") => ReviewDecision::ReviewRequired,
        _ => ReviewDecision::None,
    };
    let checks = match pr["commits"]["nodes"][0]["commit"]["statusCheckRollup"]["state"].as_str() {
        Some("SUCCESS") => ChecksRollup::Passing,
        Some("FAILURE") | Some("ERROR") => ChecksRollup::Failing,
        Some("PENDING") | Some("EXPECTED") => ChecksRollup::Pending,
        Some(_) => ChecksRollup::Pending,
        None => ChecksRollup::None,
    };
    Ok(PrLandState {
        node_id: pr["id"]
            .as_str()
            .ok_or_else(|| malformed(&format!("pull request #{number} missing id")))?
            .to_owned(),
        state,
        is_draft: pr["isDraft"].as_bool().unwrap_or(false),
        mergeable,
        merge_state,
        review,
        checks,
        base_branch: pr["baseRefName"]
            .as_str()
            .ok_or_else(|| malformed(&format!("pull request #{number} missing baseRefName")))?
            .to_owned(),
        head_commit: pr["headRefOid"]
            .as_str()
            .ok_or_else(|| malformed(&format!("pull request #{number} missing headRefOid")))?
            .to_owned(),
        merge_commit: pr["mergeCommit"]["oid"].as_str().map(str::to_owned),
        stack: parse_graphql_seat(pr),
        auto_merge_enabled: !pr["autoMergeRequest"].is_null(),
        in_merge_queue: pr["isInMergeQueue"].as_bool().unwrap_or(false),
        auto_merge_allowed: repository["autoMergeAllowed"].as_bool().unwrap_or(false),
        queue_on_base: !repository["mergeQueue"].is_null(),
        queue_method: match repository["mergeQueue"]["configuration"]["mergeMethod"].as_str() {
            Some("SQUASH") => Some(MergeMethod::Squash),
            Some("REBASE") => Some(MergeMethod::Rebase),
            Some("MERGE") => Some(MergeMethod::Merge),
            _ => None,
        },
        allows_squash: repository["squashMergeAllowed"].as_bool().unwrap_or(true),
        allows_merge: repository["mergeCommitAllowed"].as_bool().unwrap_or(true),
        allows_rebase: repository["rebaseMergeAllowed"].as_bool().unwrap_or(true),
    })
}

/// Where a segment stands in the landing story.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LandSegmentStatus {
    /// GitHub already merged this segment's PR; this run reconciles it.
    #[serde(rename_all = "camelCase")]
    Merged { number: u64, url: String },
    /// The PR this run merges — or hands to GitHub's automation.
    Landing,
    /// The bottom-most unmerged segment, and it cannot land yet; the
    /// plan's blockers carry the reasons.
    Waiting,
    /// Above the landing point: lands on a later run, once the stack below
    /// it is in and its own checks have re-run.
    Stacked,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandSegment {
    pub bookmark: String,
    /// Change ids in the segment, bottom-first.
    pub change_ids: Vec<String>,
    /// The open PR GitHub has for this bookmark, when one exists.
    pub pr: Option<PrSummary>,
    pub status: LandSegmentStatus,
}

/// A pull request that lands in the same request as the one above it in a
/// GitHub stack.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandsWith {
    pub number: u64,
    pub bookmark: String,
    /// The head the plan read. Execution refuses a different one.
    pub expected_head: String,
}

/// One landing action, in execution order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum LandAction {
    /// Mark a draft PR ready for review — a draft cannot merge, enqueue,
    /// or arm auto-merge, and landing it means publishing it.
    #[serde(rename_all = "camelCase")]
    MarkReadyPr { number: u64, bookmark: String },
    /// Merge the PR now. `expected_head` rides along as GitHub's own
    /// lease — the merge refuses if the PR's head moved since planning.
    /// A squash merge carries its trunk commit's title and body, composed
    /// from the PR and the segment's change descriptions, so carefully
    /// described local work lands as carefully described history instead
    /// of GitHub's commit-list default.
    ///
    /// In a GitHub stack the merge takes the pull requests below with it:
    /// `with` lists them, bottom first, each with the head it must still
    /// have. They land in the same request, all or none, each as its own
    /// commit; the title and message here shape `number`'s commit only.
    /// `stack` is the stack's number as planned, so execution can tell a
    /// stack that was linked, dissolved or rebuilt in between.
    #[serde(rename_all = "camelCase")]
    MergePr {
        number: u64,
        bookmark: String,
        method: MergeMethod,
        expected_head: String,
        commit_title: Option<String>,
        commit_message: Option<String>,
        #[serde(default)]
        with: Vec<LandsWith>,
        #[serde(default)]
        stack: Option<u64>,
    },
    /// After a merge in a GitHub stack, GitHub rebases the pull requests
    /// left above and pushes their branches itself, a moment after it
    /// reports the merge. Wait for `number`'s head to move off `from_head`
    /// before fetching, so the fetch brings GitHub's commits instead of
    /// racing them. When GitHub says the rebase would conflict, it leaves
    /// the branch alone and the rebase happens here, where the conflict
    /// can be resolved.
    ///
    /// `merged_here` says this run made the merge. Then a branch GitHub
    /// has neither moved nor called conflicting by the end of the wait
    /// stops the run: GitHub is about to move it, and a rebase and push
    /// from here would leave two copies of the change. A later run that
    /// finds the merge already made and the branch still unmoved takes
    /// that as GitHub leaving it alone, and rebases here.
    #[serde(rename_all = "camelCase")]
    AwaitRestack {
        number: u64,
        bookmark: String,
        from_head: String,
        #[serde(default)]
        merged_here: bool,
    },
    /// The gate behind every merge: ask the repository whether the commit
    /// GitHub names as `number`'s merge is part of trunk and holds the
    /// segment's changes, from `bottom_commit` up to `top_commit` as they
    /// were when the plan was made. Anything else stops the run here,
    /// before a rebase, a push, or a cleanup can build on a merge that
    /// did not land.
    #[serde(rename_all = "camelCase")]
    CheckLanded {
        number: u64,
        bookmark: String,
        bottom_commit: String,
        top_commit: String,
    },
    /// The PR is waiting only on conditions GitHub automates on (checks,
    /// required reviews): enable auto-merge and let GitHub finish. The
    /// reconcile happens on a later Land run, once the merge is real.
    /// `expected_head: Some` is the candidate head read at plan time;
    /// `None` is reserved for a chained hand-off after this plan rebases
    /// and pushes the bookmark, so the executor resolves and leases that
    /// resulting commit just before the mutation.
    #[serde(rename_all = "camelCase")]
    EnableAutoMerge {
        number: u64,
        bookmark: String,
        method: MergeMethod,
        #[serde(default)]
        expected_head: Option<String>,
        #[serde(default)]
        commit_title: Option<String>,
        #[serde(default)]
        commit_message: Option<String>,
    },
    /// The base branch is protected by a merge queue — the only way to
    /// land is to enqueue and let GitHub drive. The queue owns `method`;
    /// carrying it makes the actual semantics visible and lets execution
    /// detect a configuration change before enqueueing.
    #[serde(rename_all = "camelCase")]
    EnqueuePr {
        number: u64,
        bookmark: String,
        // The default keeps older persisted job outcomes readable.
        #[serde(default = "default_merge_method")]
        method: MergeMethod,
        #[serde(default)]
        expected_head: String,
    },
    /// Fetch from the remote so the merged trunk (and any branch GitHub
    /// auto-deleted on merge) arrives locally.
    #[serde(rename_all = "camelCase")]
    FetchRemote { remote: String },
    /// Rebase a stale chain — a change still sitting on the landed
    /// segment, with everything above it — onto the new trunk. `off` are
    /// the landed commits it sits on: trunk takes their place among its
    /// parents and every other parent stays, so a change that merges a
    /// side branch in keeps what the branch brings.
    #[serde(rename_all = "camelCase")]
    RebaseOntoTrunk {
        root_change: String,
        moves: u32,
        #[serde(default)]
        off: Vec<String>,
    },
    /// One batched push of the rebased stack's tracked bookmarks, so the
    /// remaining PRs show the rebased commits.
    #[serde(rename_all = "camelCase")]
    PushStack { bookmarks: Vec<String> },
    /// Point the next PR at the trunk now that everything below it is in.
    /// GitHub retargets automatically when the old base branch is deleted;
    /// the executor checks first and skips politely.
    #[serde(rename_all = "camelCase")]
    RetargetPr {
        number: u64,
        bookmark: String,
        to_base: String,
    },
    /// Point someone else's pull request at the trunk: it is based on a
    /// branch of this stack that lands in this run, and that branch is
    /// deleted afterwards. GitHub closes a pull request whose base branch
    /// is deleted; it moves one to the merged pull request's base only
    /// when its own "delete branch" does the deleting (seen on the
    /// sandbox, with a branch deleted through Git). `author` is who
    /// opened the pull request, when GitHub says.
    ///
    /// This is all a landing does for someone else's pull request. Its
    /// branch is never pushed to from here: after a squash or a rebase it
    /// still carries the commits that landed, and the pull request shows
    /// them as its own until its author rebases it. The plan and the
    /// step both say so.
    #[serde(rename_all = "camelCase")]
    RetargetOther {
        number: u64,
        #[serde(default)]
        author: Option<String>,
        branch: String,
        from_base: String,
        to_base: String,
    },
    /// Delete the landed bookmark here and on the remote — skipped
    /// politely when GitHub's delete-branch-on-merge already did. `commit`
    /// is the commit the bookmark pointed at when the plan was made, the
    /// top of what the landing check verified; a bookmark that points
    /// anywhere else by now (edited here, or pushed to on GitHub and
    /// fetched) is left in place, here and on the remote.
    #[serde(rename_all = "camelCase")]
    CleanupBookmark {
        bookmark: String,
        #[serde(default)]
        commit: String,
    },
    /// Abandon the landed segment's local changes, newest-first: a squash
    /// or rebase merge rewrites them into new trunk commits, leaving the
    /// originals as redundant mutable copies. `commits` are exactly the
    /// commits the landing check verified, and only those are abandoned:
    /// a change edited since has another commit and stays. Skipped when
    /// the refreshed snapshot shows them already in trunk's ancestry (a
    /// merge-commit landing) or already gone. `change_ids` name the same
    /// changes for display.
    #[serde(rename_all = "camelCase")]
    AbandonLanded {
        bookmark: String,
        change_ids: Vec<String>,
        #[serde(default)]
        commits: Vec<String>,
    },
}

/// One reason a land plan cannot act. `wait` says whether waiting alone
/// can clear it: true for remote conditions that settle by themselves
/// (checks running, an approval pending, GitHub still computing
/// mergeability) — what an auto-land job watches through quietly — and
/// false when the user has to act first (a draft, requested changes,
/// failing checks, an unpublished stack).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandBlocker {
    pub message: String,
    pub wait: bool,
    /// What stands in the way is that a branch moved on GitHub past what
    /// was last fetched here. Fetching brings it: an auto-land job does
    /// that once and looks again, a person is told to fetch and look.
    #[serde(default)]
    pub fetch: bool,
}

impl LandBlocker {
    pub(crate) fn needs_user(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            wait: false,
            fetch: false,
        }
    }

    pub(crate) fn transient(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            wait: true,
            fetch: false,
        }
    }

    pub(crate) fn behind_remote(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            wait: false,
            fetch: true,
        }
    }
}

/// What landing a stack will do this run, derived before anything runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandPlan {
    pub head_bookmark: String,
    pub remote: String,
    /// The trunk branch the stack lands on.
    pub base_branch: String,
    /// The options the plan was derived under — the executor's
    /// just-in-time re-checks judge by the same rules.
    #[serde(default)]
    pub options: LandOptions,
    /// The stack, bottom-up, each segment placed in the landing story.
    pub segments: Vec<LandSegment>,
    /// Everything this run will do, in order. Empty with a note in
    /// `warnings` means GitHub is already driving (auto-merge enabled, in
    /// the merge queue) and there is nothing to do but wait.
    pub actions: Vec<LandAction>,
    /// Problems that stop this run from doing anything.
    pub blockers: Vec<LandBlocker>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandStep {
    pub action: LandAction,
    pub status: SubmitStepStatus,
    /// Plain-language result: what happened, or why it was skipped.
    pub detail: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LandOutcome {
    pub steps: Vec<LandStep>,
    pub failed: bool,
}

/// The jj side of executing a land plan, host-implemented over
/// `jiji-core`'s backend (a stub in tests). Every method that mutates also
/// republishes the snapshot, and `snapshot` answers the latest one — the
/// executor's cleanup steps adapt to what the repo actually shows after
/// the fetch.
pub trait LandVcs {
    fn git_fetch(&self, remote: &str) -> Result<String, BackendError>;
    /// The latest snapshot after the steps so far.
    fn snapshot(&self) -> Result<RepoSnapshot, BackendError>;
    /// Move `root_change` and everything above it off the landed commits
    /// `landed` and onto the branch `trunk` as `remote` has it after the
    /// fetch, the commit [`LandVcs::landed`] judged the landing against
    /// (`RepoBackend::rebase_onto_trunk`). `trunk` is the plan's own
    /// branch name: what `trunk()` answers can change with a fetch, and
    /// it or the local bookmark of that name can be ahead with commits
    /// nobody pushed, which the stack would carry into its pull requests.
    /// Only the parents that landed are replaced; a change that merges a
    /// side branch in keeps the branch.
    fn rebase_onto_trunk(
        &self,
        remote: &str,
        trunk: &str,
        root_change: &str,
        landed: &[String],
    ) -> Result<String, BackendError>;
    fn push_bookmarks(&self, bookmarks: &[String], remote: &str) -> Result<String, BackendError>;
    /// Delete a local bookmark while it still points at `commit`
    /// (`RepoBackend::delete_bookmark_at`). One that moved is refused.
    fn delete_bookmark_at(&self, name: &str, commit: &str) -> Result<String, BackendError>;
    /// Abandon exactly these commits, named by commit id
    /// (`RepoBackend::abandon_landed`). None is abandoned when one of
    /// them has been rewritten since, or when a change that is not one of
    /// them sits on them: the abandon would move that change onto what
    /// was below the landed commits. When what sits on them is someone
    /// else's (a branch that is no bookmark here), that is no failure:
    /// the answer then starts with
    /// [`jiji_core::backend::LANDED_LEFT_IN_PLACE`] and says whose.
    fn abandon_changes(&self, commits: &[String]) -> Result<String, BackendError>;
    /// The remote branches that are no bookmarks here and still have any
    /// of `commits` in their history, as `name@remote`
    /// (`RepoBackend::branches_resting_on`). Read-only.
    fn resting_on(&self, commits: &[String]) -> Result<Vec<String>, BackendError>;
    /// Whether the branch `trunk`, as `remote` has it here, holds the
    /// changes from `bottom` up to `top`, on the strength of a pull
    /// request merged as the commit `landing` from the head `head`
    /// (`jiji-core`'s `RepoBackend::landed_check`). Read-only; planning
    /// asks it too.
    fn landed(
        &self,
        remote: &str,
        trunk: &str,
        landing: &str,
        head: &str,
        bottom: &str,
        top: &str,
    ) -> Result<LandedCheck, BackendError>;
    /// Whether landing the pull request that spans `bottom` to
    /// `first_top`, and then everything above it up to `tip`, one pull
    /// request at a time, would leave `trunk` as one merge of `tip` would
    /// (`RepoBackend::lands_as_tip`). Read-only, and against trunk as the
    /// last fetch left it.
    fn lands_as_tip(
        &self,
        remote: &str,
        trunk: &str,
        bottom: &str,
        first_top: &str,
        tip: &str,
    ) -> Result<TipCheck, BackendError>;
}

/// The forge side of planning and executing a land, implemented by
/// [`LandRepoForge`] over the real client, a stub in tests.
pub trait LandForge {
    /// The merged PR a branch once headed, if any — how already-merged
    /// segments are recognized without an open PR to go by.
    fn find_merged_pr(&self, branch: &str) -> Result<Option<PrSummary>, ForgeError>;
    /// Fresh land readiness for one PR, asked at plan time for the
    /// landing candidate and re-asked just before the merge.
    fn pr_land_state(&self, number: u64, base: &str) -> Result<PrLandState, ForgeError>;
    fn merge_pr(
        &self,
        number: u64,
        method: MergeMethod,
        expected_head: &str,
        commit_title: Option<&str>,
        commit_message: Option<&str>,
    ) -> Result<(), ForgeError>;
    fn enable_auto_merge(
        &self,
        node_id: &str,
        method: MergeMethod,
        expected_head: &str,
        commit_title: Option<&str>,
        commit_message: Option<&str>,
    ) -> Result<(), ForgeError>;
    fn enqueue_pr(&self, node_id: &str, expected_head: &str) -> Result<(), ForgeError>;
    fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError>;
    fn mark_ready(&self, node_id: &str) -> Result<(), ForgeError>;
    /// Every open pull request whose base is `base`, asked of GitHub at
    /// the moment a landed branch is about to be deleted: GitHub closes
    /// the pull requests based on a branch that is deleted, so none may
    /// be missed, and the batched list can be cut short or out of date.
    fn open_prs_based_on(&self, base: &str) -> Result<Vec<PrSummary>, ForgeError>;
    /// Merge a pull request that sits in a GitHub stack, with every open
    /// pull request below it, and wait for GitHub to finish: the one
    /// endpoint GitHub accepts for stacked pull requests. `bypass` asks
    /// GitHub to skip the rules this user may bypass, which it allows for
    /// the bottom pull request alone.
    ///
    /// The answer is where the request ended. GitHub answers "enqueued",
    /// not "merged", for a pull request that was already in a merge
    /// queue, whatever was asked.
    fn merge_stacked(
        &self,
        number: u64,
        method: MergeMethod,
        expected_head: &str,
        commit_title: Option<&str>,
        commit_message: Option<&str>,
        bypass: bool,
    ) -> Result<AsyncMerge, ForgeError>;
    /// Add a stacked pull request, and the ones below it, to the base
    /// branch's merge queue.
    fn enqueue_stacked(&self, number: u64, expected_head: &str)
        -> Result<AsyncMerge, ForgeError>;
    /// Wait for GitHub to rebase the rest of a stack after a merge:
    /// whether `number`'s head moved off `from_head`, GitHub reported the
    /// rebase would conflict, or neither happened for the whole wait.
    fn await_restack(&self, number: u64, from_head: &str) -> Result<Restack, ForgeError>;
}

/// [`LandForge`] over the real GitHub client, bound to a detected repo.
pub struct LandRepoForge<'a> {
    pub client: &'a crate::github::GitHubClient,
    pub repo: &'a ForgeRepo,
}

impl LandForge for LandRepoForge<'_> {
    fn find_merged_pr(&self, branch: &str) -> Result<Option<PrSummary>, ForgeError> {
        self.client
            .find_merged_pr(&self.repo.owner, &self.repo.name, branch)
    }

    fn pr_land_state(&self, number: u64, base: &str) -> Result<PrLandState, ForgeError> {
        self.client
            .pr_land_state(&self.repo.owner, &self.repo.name, number, base)
    }

    fn open_prs_based_on(&self, base: &str) -> Result<Vec<PrSummary>, ForgeError> {
        self.client
            .open_prs_based_on(&self.repo.owner, &self.repo.name, base)
    }

    fn merge_pr(
        &self,
        number: u64,
        method: MergeMethod,
        expected_head: &str,
        commit_title: Option<&str>,
        commit_message: Option<&str>,
    ) -> Result<(), ForgeError> {
        self.client.merge_pr(
            &self.repo.owner,
            &self.repo.name,
            number,
            method,
            expected_head,
            commit_title,
            commit_message,
        )
    }

    fn enable_auto_merge(
        &self,
        node_id: &str,
        method: MergeMethod,
        expected_head: &str,
        commit_title: Option<&str>,
        commit_message: Option<&str>,
    ) -> Result<(), ForgeError> {
        self.client.enable_auto_merge(
            node_id,
            method,
            expected_head,
            commit_title,
            commit_message,
        )
    }

    fn enqueue_pr(&self, node_id: &str, expected_head: &str) -> Result<(), ForgeError> {
        self.client.enqueue_pr(node_id, expected_head)
    }

    fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError> {
        self.client
            .update_pr_base(&self.repo.owner, &self.repo.name, number, base)
    }

    fn mark_ready(&self, node_id: &str) -> Result<(), ForgeError> {
        self.client.mark_ready(node_id)
    }

    fn merge_stacked(
        &self,
        number: u64,
        method: MergeMethod,
        expected_head: &str,
        commit_title: Option<&str>,
        commit_message: Option<&str>,
        bypass: bool,
    ) -> Result<AsyncMerge, ForgeError> {
        self.client.merge_async(
            &self.repo.owner,
            &self.repo.name,
            number,
            method,
            expected_head,
            commit_title,
            commit_message,
            bypass,
            false,
        )
    }

    fn enqueue_stacked(
        &self,
        number: u64,
        expected_head: &str,
    ) -> Result<AsyncMerge, ForgeError> {
        self.client.merge_async(
            &self.repo.owner,
            &self.repo.name,
            number,
            MergeMethod::Squash,
            expected_head,
            None,
            None,
            false,
            true,
        )
    }

    fn await_restack(&self, number: u64, from_head: &str) -> Result<Restack, ForgeError> {
        self.client
            .await_restack(&self.repo.owner, &self.repo.name, number, from_head)
    }
}

/// How the landing candidate reads right now — shared by plan (to shape
/// the actions) and execute (the just-in-time re-check before merging).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Readiness {
    /// Mergeable right now.
    Ready,
    /// Merged since the state was last read.
    AlreadyMerged,
    /// GitHub's automation is already driving this PR.
    AutomationRunning(String),
    /// Waiting only on conditions GitHub automates on.
    WaitingOnAutomatable(Vec<String>),
    /// Cannot land right now; each blocker says whether waiting can clear
    /// it on its own.
    Blocked(Vec<LandBlocker>),
}

/// Classify a fresh [`PrLandState`] for a PR expected to land on `trunk`
/// and to target `base`: trunk itself, or in a GitHub stack the branch of
/// the pull request below.
///
/// The options shape the judgment: `bypass` waves through the soft
/// blockers and waits (requested changes, failing or pending checks, a
/// required review) — GitHub itself enforces whether the user may — while
/// hard impossibilities (closed, conflicting, wrong base, a draft) block
/// regardless. A merge-state that says the button is green right now
/// (CLEAN/UNSTABLE/HAS_HOOKS) also clears the failing-checks blocker and
/// the waits: whatever the full rollup counts, nothing *required* is
/// outstanding. Requested changes still block without bypass even when
/// mergeable — a human asked for changes, and landing over them silently
/// is not this tool's call.
pub(crate) fn classify_candidate(
    number: u64,
    land: &PrLandState,
    base: &str,
    trunk: &str,
    options: &LandOptions,
) -> Readiness {
    match land.state {
        PrState::Merged => return Readiness::AlreadyMerged,
        PrState::Closed => {
            return Readiness::Blocked(vec![LandBlocker::needs_user(format!(
                "#{number} was closed on GitHub without merging — reopen it or publish again"
            ))])
        }
        PrState::Open => {}
    }
    // Bypass is an explicit request to try a direct admin merge even when
    // GitHub automation is already armed. Without it, the existing
    // hand-off owns the PR and another mutation would only fight it.
    if land.in_merge_queue && !options.bypass {
        return Readiness::AutomationRunning(format!(
            "#{number} is already in the merge queue; GitHub lands it from here — \
             run Land again afterwards to reconcile"
        ));
    }
    if land.auto_merge_enabled && !options.bypass {
        return Readiness::AutomationRunning(format!(
            "auto-merge is already enabled on #{number}; GitHub merges it once its \
             requirements are met — run Land again afterwards to reconcile"
        ));
    }
    let merges_now = land.merge_state.merges_now();
    let mut blockers: Vec<LandBlocker> = Vec::new();
    if land.is_draft {
        blockers.push(LandBlocker::needs_user(format!(
            "#{number} is still a draft — mark it ready for review first"
        )));
    }
    if land.base_branch != base {
        blockers.push(LandBlocker::needs_user(format!(
            "#{number} still targets \u{201c}{}\u{201d}, not \u{201c}{base}\u{201d} — \
             publish the stack to retarget it first",
            land.base_branch
        )));
    }
    match land.mergeable {
        Mergeable::Conflicting => blockers.push(LandBlocker::needs_user(format!(
            "#{number} has merge conflicts with \u{201c}{trunk}\u{201d} — rebase onto \
             the fetched trunk, publish, and land again"
        ))),
        Mergeable::Unknown => blockers.push(LandBlocker::transient(format!(
            "GitHub is still working out whether #{number} merges cleanly — plan \
             again in a moment"
        ))),
        Mergeable::Mergeable => {}
    }
    if land.review == ReviewDecision::ChangesRequested && !options.bypass {
        blockers.push(LandBlocker::needs_user(format!(
            "changes were requested on #{number}"
        )));
    }
    if land.checks == ChecksRollup::Failing && !merges_now && !options.bypass {
        blockers.push(LandBlocker::needs_user(format!(
            "#{number}'s checks are failing"
        )));
    }
    if land.merge_state == MergeStateStatus::Dirty
        && land.mergeable != Mergeable::Conflicting
    {
        blockers.push(LandBlocker::needs_user(format!(
            "#{number} has merge conflicts with \u{201c}{trunk}\u{201d} — rebase onto \
             the fetched trunk, publish, and land again"
        )));
    }
    if land.merge_state == MergeStateStatus::Behind
        && !land.queue_on_base
        && !options.bypass
    {
        blockers.push(LandBlocker::needs_user(format!(
            "#{number} is behind \u{201c}{trunk}\u{201d} — rebase onto the fetched \
             trunk, publish, and land again"
        )));
    }
    if !blockers.is_empty() {
        return Readiness::Blocked(blockers);
    }
    if options.bypass || merges_now {
        return Readiness::Ready;
    }
    // What remains are the wait-states GitHub's own automation exists for.
    let mut waits: Vec<String> = Vec::new();
    if land.checks == ChecksRollup::Pending {
        waits.push(format!("#{number}'s checks are still running"));
    }
    if land.review == ReviewDecision::ReviewRequired {
        waits.push(format!("#{number} still needs an approving review"));
    }
    if land.merge_state == MergeStateStatus::Behind {
        waits.push(format!(
            "#{number} is behind \u{201c}{trunk}\u{201d}; the merge queue updates it"
        ));
    }
    if land.merge_state == MergeStateStatus::Blocked && waits.is_empty() {
        waits.push(format!(
            "GitHub reports #{number} is blocked by a repository requirement"
        ));
    }
    if waits.is_empty() {
        Readiness::Ready
    } else {
        Readiness::WaitingOnAutomatable(waits)
    }
}

/// The merge method for a repo's capabilities. A requested method is
/// honored only if the repo allows it (`None` answered otherwise — the
/// caller phrases the blocker); with nothing requested, squash is
/// preferred (jjpr's default and the stacked-PR convention), then rebase,
/// then merge.
pub(crate) fn pick_method(
    land: &PrLandState,
    requested: Option<MergeMethod>,
) -> Option<MergeMethod> {
    let allows = |method: MergeMethod| match method {
        MergeMethod::Squash => land.allows_squash,
        MergeMethod::Rebase => land.allows_rebase,
        MergeMethod::Merge => land.allows_merge,
    };
    match requested {
        Some(method) => allows(method).then_some(method),
        None => [MergeMethod::Squash, MergeMethod::Rebase, MergeMethod::Merge]
            .into_iter()
            .find(|method| allows(*method)),
    }
}

/// The squash commit's title and body: `PR title (#N)` — GitHub's own
/// squash-title convention — with the segment's change descriptions as
/// the body. A single change whose summary line repeats the PR title
/// contributes only its body, so nothing is said twice.
fn squash_commit(pr: &PrSummary, nodes: &[&GraphNode]) -> (String, String) {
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
    (title, message)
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

/// Whether GitHub's full oid names the commit a snapshot node carries
/// (snapshot commit ids are unique prefixes).
pub(crate) fn same_commit(full: &str, short: &str) -> bool {
    !short.is_empty() && full.starts_with(short)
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

/// "a.txt, b.txt and 3 more".
fn path_list(paths: &[String], more: u32) -> String {
    let mut list = paths.join(", ");
    if more > 0 {
        list.push_str(&format!(" and {more} more"));
    }
    list
}

fn merged_elsewhere(number: u64, bookmark: &str, into: &str, trunk: &str) -> String {
    if into == trunk {
        // GitHub names trunk and a commit trunk does not have: the branch
        // was rewritten, or the commit never reached it.
        return format!(
            "#{number} ({bookmark}) is closed as merged on GitHub, but the commit it \
             merged as is not part of \u{201c}{trunk}\u{201d} and \u{201c}{trunk}\u{201d} does \
             not hold its changes — publish the stack to open a new pull request for them"
        );
    }
    format!(
        "#{number} ({bookmark}) is closed as merged on GitHub, but it merged into \
         \u{201c}{into}\u{201d}, not \u{201c}{trunk}\u{201d}, so its changes have not \
         landed — publish the stack to open a new pull request for them"
    )
}

/// The commits are in trunk's history and their content is not: the merge
/// that took the branch in dropped it. There is nothing to rebase or
/// publish again from commits trunk already has, so the bookmark stays.
fn kept_nothing(number: u64, bookmark: &str, trunk: &str, paths: &[String], more: u32) -> String {
    format!(
        "#{number} is merged on GitHub and the commits under \u{201c}{bookmark}\u{201d} are \
         part of \u{201c}{trunk}\u{201d}'s history, but the merge that brought them in did not \
         keep their changes ({}). \u{201c}{bookmark}\u{201d} was left alone: it is what still \
         names that work",
        path_list(paths, more)
    )
}

/// `same_head` says the pull request was merged from the commit the
/// bookmark has here. When it was not, that is the likelier story than a
/// merge that lost something: the branch name had an earlier pull request,
/// or the changes were edited after it merged.
fn missing_changes(
    number: u64,
    bookmark: &str,
    trunk: &str,
    same_head: bool,
    paths: &[String],
    more: u32,
) -> String {
    let paths = path_list(paths, more);
    if same_head {
        format!(
            "#{number} is merged on GitHub, but \u{201c}{trunk}\u{201d} does not hold \
             everything under \u{201c}{bookmark}\u{201d} ({paths}) — rebase onto the fetched \
             trunk and publish to open a pull request for what is left"
        )
    } else {
        format!(
            "#{number} is merged on GitHub, but it was merged from another commit than \
             \u{201c}{bookmark}\u{201d} has here, and \u{201c}{trunk}\u{201d} does not hold \
             everything under \u{201c}{bookmark}\u{201d} ({paths}) — rebase onto the fetched \
             trunk and publish to open a pull request for what is left"
        )
    }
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
    let mut blockers: Vec<LandBlocker> = Vec::new();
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
    crate::remote::check_push(snapshot, &repo.remote)?;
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
    let mut blockers: Vec<LandBlocker> = Vec::new();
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
                    let (commit_title, commit_message) = match method {
                        MergeMethod::Squash => {
                            let (title, message) =
                                squash_commit(top_pr, &raw_segments[top_index].nodes);
                            (Some(title), Some(message))
                        }
                        _ => (None, None),
                    };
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
                        let (commit_title, commit_message) = match method {
                            MergeMethod::Squash => {
                                let (title, message) = squash_commit(pr, &raw.nodes);
                                (Some(title), Some(message))
                            }
                            _ => (None, None),
                        };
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
            let (commit_title, commit_message) = match method {
                MergeMethod::Squash => {
                    let (title, message) = squash_commit(pr, &raw_segments[next.raw_index].nodes);
                    (Some(title), Some(message))
                }
                _ => (None, None),
            };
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
fn retarget_other(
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

#[cfg(test)]
mod tests;
