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
use crate::submit::{remote_holding_unmerged, SubmitStepStatus};

mod execute;
mod plan;

pub use execute::execute_land;
pub use plan::plan_land;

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
    fn service_name(&self) -> &'static str {
        "GitHub"
    }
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
                "#{number} was closed without merging — reopen it or publish again"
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
            "auto-merge is already enabled on #{number}. It merges once its \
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
            "The server is still working out whether #{number} merges cleanly — plan \
             again in a moment"
        ))),
        Mergeable::Mergeable => {}
    }
    if land.review == ReviewDecision::ChangesRequested && !options.bypass {
        blockers.push(LandBlocker::needs_user(format!(
            "changes were requested on #{number}"
        )));
    }
    if land.checks == ChecksRollup::Warning {
        blockers.push(LandBlocker::needs_user(format!(
            "A check on #{number} reported a warning. Inspect it on the service before landing."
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
            "The server reports #{number} is blocked by a repository requirement"
        ));
    }
    if waits.is_empty() {
        Readiness::Ready
    } else {
        Readiness::WaitingOnAutomatable(waits)
    }
}

// A review, draft or failing required check can arrive after the
// preview. Bypass only applies to direct merges, never automation.
fn automation_status(
    number: u64,
    land: &PrLandState,
    trunk: &str,
) -> Result<Option<String>, String> {
    match classify_candidate(
        number,
        land,
        &land.base_branch,
        trunk,
        &LandOptions::default(),
    ) {
        Readiness::Ready | Readiness::WaitingOnAutomatable(_) => Ok(None),
        Readiness::AutomationRunning(note) => Ok(Some(note)),
        Readiness::AlreadyMerged => Ok(Some(format!(
            "#{number} already merged — run Land again to reconcile"
        ))),
        Readiness::Blocked(blockers) => Err(blockers
            .into_iter()
            .map(|b| b.message)
            .collect::<Vec<_>>()
            .join("; ")),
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

/// Whether GitHub's full oid names the commit a snapshot node carries
/// (snapshot commit ids are unique prefixes).
pub(crate) fn same_commit(full: &str, short: &str) -> bool {
    !short.is_empty() && full.starts_with(short)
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
            "#{number} ({bookmark}) is closed as merged, but the commit it \
             merged as is not part of \u{201c}{trunk}\u{201d} and \u{201c}{trunk}\u{201d} does \
             not hold its changes — publish the stack to open a new pull request for them"
        );
    }
    format!(
        "#{number} ({bookmark}) is closed as merged, but it merged into \
         \u{201c}{into}\u{201d}, not \u{201c}{trunk}\u{201d}, so its changes have not \
         landed — publish the stack to open a new pull request for them"
    )
}

/// The commits are in trunk's history and their content is not: the merge
/// that took the branch in dropped it. There is nothing to rebase or
/// publish again from commits trunk already has, so the bookmark stays.
fn kept_nothing(number: u64, bookmark: &str, trunk: &str, paths: &[String], more: u32) -> String {
    format!(
        "#{number} is marked merged and the commits under \u{201c}{bookmark}\u{201d} are \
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
            "#{number} is marked merged, but \u{201c}{trunk}\u{201d} does not hold \
             everything under \u{201c}{bookmark}\u{201d} ({paths}) — rebase onto the fetched \
             trunk and publish to open a pull request for what is left"
        )
    } else {
        format!(
            "#{number} is marked merged, but it was merged from another commit than \
             \u{201c}{bookmark}\u{201d} has here, and \u{201c}{trunk}\u{201d} does not hold \
             everything under \u{201c}{bookmark}\u{201d} ({paths}) — rebase onto the fetched \
             trunk and publish to open a pull request for what is left"
        )
    }
}

#[cfg(test)]
mod tests;
