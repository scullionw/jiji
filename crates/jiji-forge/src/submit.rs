//! The submit engine: analyze a bookmark's stack from the repo snapshot,
//! plan the minimum set of remote actions, then execute the plan.
//!
//! The shape is jjpr's: every submission
//! derives an explicit plan first — which bookmarks push, which PRs open
//! and against which bases, which existing PRs retarget — and execution
//! walks that plan. That is what makes submit idempotent: re-running
//! against an already-consistent stack plans nothing, and "the stack is up
//! to date" is an empty action list, not a special case. The plan is a
//! plain DTO, so the Publish section renders exactly what will run and
//! the CLI prints the same object.
//!
//! Re-submitting also reconciles what GitHub shows: existing PR titles and
//! descriptions update from the commits through the fingerprint machinery
//! in [`crate::reconcile`] (hand edits are detected and respected, never
//! clobbered), and every PR in a multi-PR stack carries the stack-info
//! comment from [`crate::comment`], edited in place on later submits.
//!
//! New PRs open ready for review unless the plan is switched to drafts
//! ([`SubmitOptions::draft`]); an existing PR's draft flag
//! is never changed here — [`crate::readiness`] owns that.
//!
//! Two things about GitHub shape the order a plan runs in. GitHub closes
//! a pull request as merged the moment its head is reachable from its
//! base branch, and a reorder pushed with the old bases in place does
//! exactly that to the pull request that moved down: the branch above it
//! is still its base and now contains it. So every pull request whose
//! base changes points at trunk before the push, and at its new base
//! after. And a pull request in a GitHub stack cannot be retargeted at
//! all, nor a stack reordered: the stack is dissolved first and linked
//! again at the end.
//!
//! A chain becomes a GitHub stack only when asked ([`StackLink::Link`]);
//! once it is one, by Jiji or by anyone on github.com, every later plan
//! reads that from GitHub and keeps the stack in step with the local
//! chain without being asked.
//!
//! A remote-only base belongs to its owner. Only local segments get
//! pushes, pull requests and comments. Land handles already-merged PRs.

mod series;
pub use series::preview_series;
mod stack;
pub(crate) use stack::on_top_of;

use jiji_core::snapshot::{GitRemote, GraphNode, RepoSnapshot, SyncState, TakenOver};
use jiji_core::BackendError;
use serde::{Deserialize, Serialize};

use crate::comment::{inherit_fossils, parse_stack_data, render_stack_comment, StackEntry};
use crate::error::ForgeError;
use crate::github::GitHubClient;
use crate::pr::{PrSummary, RepoPrState};
use crate::reconcile::{plan_pr_text, TextWarning};
use crate::remote::ForgeRepo;
use crate::template::{new_pr_body, PrTemplate};

/// What a submit plan starts from: a stack's top bookmark — or, for a
/// stack whose head carries no bookmark yet, the head change itself, with
/// the branch name derived from the work ([`crate::naming`]) and the
/// bookmark created by the plan on confirm. jjpr has no second form (it
/// submits only up to the topmost existing bookmark); Jiji adds it so
/// inventing a bookmark by hand stops being part of the publish flow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SubmitHead {
    /// Publish the stack under this local non-trunk bookmark.
    #[serde(rename_all = "camelCase")]
    Bookmark { name: String },
    /// Publish the stack under this change (a snapshot node id). When the
    /// change turns out to carry a bookmark, this is the bookmark form;
    /// otherwise the top segment gets a derived name.
    #[serde(rename_all = "camelCase")]
    Change { change: String },
}

/// What to do about GitHub's own stacked pull requests when publishing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StackLink {
    /// Leave it as GitHub has it: a chain that is a GitHub stack stays
    /// one and follows the local order; a plain chain stays plain.
    #[default]
    Follow,
    /// Link the stack's pull requests as a GitHub stack.
    Link,
    /// Dissolve the GitHub stack; the pull requests stay, as a plain chain.
    Unlink,
    /// What [`StackLink::Follow`] becomes under the setting that links new
    /// stacks without being asked: a chain that is not a GitHub stack is
    /// linked by the publish that opens a pull request for it, and is
    /// otherwise left as it is. Where the repository has no GitHub
    /// stacks, the pull requests stay a plain chain and the publish does
    /// not fail for it.
    LinkNew,
}

/// How the user asked this publish to run. The options ride on the plan,
/// so the re-derivation before execution judges by the same ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitOptions {
    #[serde(default)]
    pub stack: StackLink,
    /// Only new PRs are opened as drafts.
    #[serde(default)]
    pub draft: bool,
    /// Split a linear series at every nonempty change.
    #[serde(default)]
    pub per_change: bool,
    /// Overrides for newly created bookmarks by exact snapshot node ID.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub branch_names: std::collections::BTreeMap<String, String>,
}

impl SubmitOptions {
    /// These options under the setting that links new stacks as GitHub
    /// stacks. A choice made for this publish (to link, or to dissolve)
    /// stands either way; only a publish that was not told anything
    /// follows the setting.
    pub fn under_setting(mut self, link_new_stacks: bool) -> Self {
        if link_new_stacks && self.stack == StackLink::Follow {
            self.stack = StackLink::LinkNew;
        }
        self
    }
}

/// One publishable run of changes under a bookmark, listed bottom-up in
/// [`SubmitPlan::segments`]. Mirrors jjpr's segment: the commits between
/// the bookmark below (or trunk) and this segment's bookmark.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitSegment {
    pub bookmark: String,
    /// Branch this segment's PR merges into: the stack base for the
    /// bottom segment, the bookmark below otherwise.
    pub base: String,
    /// Change ids in the segment, bottom-first.
    pub change_ids: Vec<String>,
    /// PR title the segment would get (or has): the bottom change's
    /// description first line.
    pub title: String,
    /// The open PR GitHub already has for this bookmark, when one exists.
    pub pr: Option<PrSummary>,
    /// Set when this segment's branch was someone else's and was taken
    /// over here ([`crate::takeover`]): for which pull request, and whose.
    /// A plan that pushes it says so.
    #[serde(default)]
    pub taken_over: Option<TakenOver>,
}

/// One remote action the plan will run, in execution order.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum SubmitAction {
    /// Create a local bookmark at an unbookmarked stack head, its name
    /// derived from the segment's bottom change description
    /// ([`crate::naming`]). Runs before every push — the branch has to
    /// exist to push — through the same mutation plumbing as the
    /// workbench's own bookmark action.
    #[serde(rename_all = "camelCase")]
    CreateBookmark { bookmark: String, change: String },
    /// Update the remote branch behind a bookmark (`jj git push`); all
    /// pushes in a plan run as one batched operation.
    #[serde(rename_all = "camelCase")]
    Push { bookmark: String, create: bool },
    /// Open a pull request for a segment.
    #[serde(rename_all = "camelCase")]
    CreatePr {
        bookmark: String,
        base: String,
        title: String,
        body: String,
        /// Open it as a draft, which requests no reviews until marked ready.
        draft: bool,
    },
    /// Point an existing PR at the base the stack shape expects.
    #[serde(rename_all = "camelCase")]
    RetargetPr {
        number: u64,
        bookmark: String,
        from_base: String,
        to_base: String,
    },
    /// Rewrite an existing PR's Jiji-managed text from the commits. Hand
    /// edits survive: the managed description section is fingerprinted
    /// (`crate::reconcile`), so only text Jiji provably wrote is replaced,
    /// and user prose outside the sentinels is preserved verbatim.
    #[serde(rename_all = "camelCase")]
    UpdatePrText {
        number: u64,
        bookmark: String,
        /// The title to set; `None` leaves the PR's title alone.
        title: Option<String>,
        /// The full replacement body, managed section and fingerprints
        /// rewritten, user text carried over.
        body: String,
        /// True when nothing visible changes — the write only records
        /// Jiji's fingerprints on a PR it recognizes as its own.
        seed: bool,
    },
    /// Take the unmerged pull requests out of GitHub stack `stack`. They
    /// keep their bases and go back to being a plain chain. GitHub has no
    /// way to reorder a stack, insert into one, or retarget a pull request
    /// inside one, so a chain that changed shape leaves its stack first
    /// and is linked again by a `LinkStack` at the end of the same plan.
    /// `members` are the open pull requests in the stack when the plan was
    /// made, bottom first: everyone the dissolve takes out, whoever opened
    /// them. A plan confirmed in the app is refused when they have changed
    /// by the time it runs.
    #[serde(rename_all = "camelCase")]
    Unstack {
        stack: u64,
        #[serde(default)]
        members: Vec<u64>,
    },
    /// Link pull requests as a GitHub stack: all of them as a new stack,
    /// or with `onto` the listed ones on top of that existing stack.
    /// Bottom first, by bookmark; the numbers of pull requests this plan
    /// creates are only known once it runs. `above` are pull requests
    /// that sat above the published head in a stack this plan dissolves
    /// and still chain on top of it: they go back into the new stack, on
    /// top, so a publish of part of a chain does not drop the rest of it
    /// from GitHub's stack.
    #[serde(rename_all = "camelCase")]
    LinkStack {
        bookmarks: Vec<String>,
        #[serde(default)]
        onto: Option<u64>,
        #[serde(default)]
        above: Vec<u64>,
    },
    /// Post or refresh the stack-info comment that explains the stack to
    /// GitHub readers.
    #[serde(rename_all = "camelCase")]
    SyncStackComment {
        bookmark: String,
        /// The PR's number; `None` when the PR is created earlier in this
        /// same plan and the number is not known yet.
        number: Option<u64>,
        /// True posts a new comment; false edits the existing one.
        create: bool,
    },
}

/// Repository state tied to a live plan. Git URLs can contain credentials,
/// so neither JSON output nor diagnostic logs include them.
#[derive(Clone, PartialEq)]
pub struct SubmitGuard {
    destination: GitRemote,
    operation: Option<String>,
}

impl std::fmt::Debug for SubmitGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SubmitGuard")
            .field("operation", &self.operation)
            .finish_non_exhaustive()
    }
}

/// What submitting a stack will do, derived before anything runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitPlan {
    #[serde(skip)]
    pub guard: Option<SubmitGuard>,
    /// The bookmark the plan publishes up to: the stack's top bookmark,
    /// or — planning from an unbookmarked head — the derived name the
    /// plan's `CreateBookmark` action brings into being.
    pub head_bookmark: String,
    /// Git remote the pushes go to — the detected forge repo's remote.
    pub remote: String,
    /// Target of the bottom PR, either trunk or a remote-only base.
    pub base_branch: String,
    /// The options the plan was derived under.
    #[serde(default)]
    pub options: SubmitOptions,
    /// The stack's publishable segments, bottom-up.
    pub segments: Vec<SubmitSegment>,
    /// Everything that will run, in order. Empty means up to date.
    pub actions: Vec<SubmitAction>,
    /// Problems that stop the plan from running at all (undescribed or
    /// conflicted commits in a pushed segment, a conflicted bookmark).
    pub blockers: Vec<String>,
    /// Worth knowing, but the plan still runs.
    pub warnings: Vec<String>,
    /// The stack-info comment as it will read, rendered for the panel
    /// when the plan syncs comments (PRs created by this plan appear as
    /// plain names — their links exist only after execution).
    pub stack_comment_preview: Option<String>,
    /// Where the repo's PR template lives, when trunk carries one and this
    /// plan creates a PR whose body folds it in — so the panel can say new
    /// descriptions start from it.
    pub pr_template_path: Option<String>,
}

/// Per-action result of executing a plan.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SubmitStepStatus {
    Done,
    Failed,
    /// Not attempted because an earlier step failed (or a blocker stopped
    /// the plan).
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitStep {
    pub action: SubmitAction,
    pub status: SubmitStepStatus,
    /// Plain-language result: the push summary, or the failure message.
    pub detail: Option<String>,
    /// The PR a `CreatePr` step opened, for linking out.
    pub pr: Option<PrSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitOutcome {
    pub steps: Vec<SubmitStep>,
    pub failed: bool,
}

/// The jj side of executing a plan, host-implemented over `jiji-core`'s
/// `RepoBackend::push_bookmarks` (a stub in tests). One call pushes all of
/// a plan's bookmarks as one operation, exactly like `jj git push -b a -b
/// b`; the returned string is the outcome summary.
pub trait SubmitVcs {
    fn push_confirmed(
        &self,
        bookmarks: &[String],
        remote: &GitRemote,
        _expected: Option<&str>,
    ) -> Result<String, BackendError> {
        self.push_bookmarks(bookmarks, &remote.name)
    }
    /// Return the operation to use for the push. Only a backend that
    /// creates the entire batch atomically can support multiple names.
    fn create_batch(
        &self,
        targets: &[(String, String)],
        _expected: Option<&str>,
    ) -> Result<(String, Option<String>), BackendError> {
        let [(name, change)] = targets else {
            return Err(BackendError::MutationFailed(
                "This backend cannot create a batch of bookmarks.".into(),
            ));
        };
        self.create_bookmark(name, change)
            .map(|summary| (summary, None))
    }
    fn push_bookmarks(&self, bookmarks: &[String], remote: &str) -> Result<String, BackendError>;
    /// `jj bookmark create <name> -r <change>` for a derived head
    /// bookmark, run before the pushes so the branch exists to push; the
    /// returned string is the outcome summary.
    fn create_bookmark(&self, name: &str, change: &str) -> Result<String, BackendError>;
}

/// A PR's existing Jiji stack comment, found by its sentinel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExistingComment {
    pub id: u64,
    pub body: String,
}

/// Where planning reads existing stack comments from. Split out of
/// [`SubmitForge`] because planning only reads — a stub answering `None`
/// keeps plan tests network-free.
pub trait StackCommentSource {
    fn stack_comment(&self, number: u64) -> Result<Option<ExistingComment>, ForgeError>;
}

/// The forge side of executing a plan; implemented by [`RepoForge`] over
/// the real client, a stub in tests.
pub trait SubmitForge: StackCommentSource {
    fn create_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<PrSummary, ForgeError>;
    fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError>;
    fn update_pr_text(
        &self,
        number: u64,
        title: Option<&str>,
        body: &str,
    ) -> Result<(), ForgeError>;
    fn create_comment(&self, number: u64, body: &str) -> Result<(), ForgeError>;
    fn update_comment(&self, comment_id: u64, body: &str) -> Result<(), ForgeError>;
    /// Link pull requests, bottom first, as a new GitHub stack; answers
    /// the stack's number.
    fn create_stack(&self, pull_requests: &[u64]) -> Result<u64, ForgeError>;
    /// Put pull requests, bottom first, on top of an existing GitHub stack.
    fn add_to_stack(&self, stack: u64, pull_requests: &[u64]) -> Result<(), ForgeError>;
    /// Take the unmerged pull requests out of a GitHub stack.
    /// Answers the open pull requests GitHub left in the stack (it
    /// documents keeping one that is queued to merge).
    fn unstack(&self, stack: u64) -> Result<Vec<u64>, ForgeError>;
}

/// [`SubmitForge`] over the real GitHub client, bound to a detected repo.
pub struct RepoForge<'a> {
    pub client: &'a GitHubClient,
    pub repo: &'a ForgeRepo,
}

impl StackCommentSource for RepoForge<'_> {
    fn stack_comment(&self, number: u64) -> Result<Option<ExistingComment>, ForgeError> {
        self.client
            .stack_comment(&self.repo.owner, &self.repo.name, number)
    }
}

impl SubmitForge for RepoForge<'_> {
    fn create_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<PrSummary, ForgeError> {
        self.client.create_pr(
            &self.repo.owner,
            &self.repo.name,
            title,
            body,
            head,
            base,
            draft,
        )
    }

    fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError> {
        self.client
            .update_pr_base(&self.repo.owner, &self.repo.name, number, base)
    }

    fn update_pr_text(
        &self,
        number: u64,
        title: Option<&str>,
        body: &str,
    ) -> Result<(), ForgeError> {
        self.client
            .update_pr_text(&self.repo.owner, &self.repo.name, number, title, body)
    }

    fn create_comment(&self, number: u64, body: &str) -> Result<(), ForgeError> {
        self.client
            .create_comment(&self.repo.owner, &self.repo.name, number, body)
    }

    fn update_comment(&self, comment_id: u64, body: &str) -> Result<(), ForgeError> {
        self.client
            .update_comment(&self.repo.owner, &self.repo.name, comment_id, body)
    }

    fn create_stack(&self, pull_requests: &[u64]) -> Result<u64, ForgeError> {
        self.client
            .create_stack(&self.repo.owner, &self.repo.name, pull_requests)
            .map_err(|err| no_stacks_here(err, self.repo))
    }

    fn add_to_stack(&self, stack: u64, pull_requests: &[u64]) -> Result<(), ForgeError> {
        self.client
            .add_to_stack(&self.repo.owner, &self.repo.name, stack, pull_requests)
            .map_err(|err| no_stacks_here(err, self.repo))
    }

    fn unstack(&self, stack: u64) -> Result<Vec<u64>, ForgeError> {
        self.client
            .unstack(&self.repo.owner, &self.repo.name, stack)
            .map_err(|err| no_stacks_here(err, self.repo))
    }
}

/// The stacks endpoints answer a bare 404 on a host or repository that
/// does not have GitHub's stacked pull requests; say that instead.
fn no_stacks_here(err: ForgeError, repo: &ForgeRepo) -> ForgeError {
    match err {
        ForgeError::NotFound(_) => ForgeError::NoStacks(format!(
            "{}/{} on {} does not offer GitHub's stacked pull requests",
            repo.owner, repo.name, repo.host
        )),
        other => other,
    }
}

/// One segment as the planner iterates it: a name to publish through,
/// the changes it covers, and — for the derived top segment of an
/// unbookmarked head — the change the new bookmark is created at.
struct PlannedSegment<'a> {
    name: String,
    nodes: Vec<&'a GraphNode>,
    create_at: Option<String>,
}

/// Steps collected per branch, before GitHub's ordering constraints.
#[derive(Default)]
struct Pending {
    pushes: Vec<SubmitAction>,
    creates: Vec<SubmitAction>,
    text_actions: Vec<SubmitAction>,
    // Number, head, old base, new base.
    rebases: Vec<(u64, String, String, String)>,
    live: Vec<(String, Option<PrSummary>)>,
}

/// Resolve a submit head into bottom-up planned segments. A bookmark head
/// is the classic walk; a change head walks from that node, and when
/// changes remain above the last bookmarked one, they become the derived
/// top segment — named from its bottom change's description, stepping
/// around every name the repo already uses (local bookmarks, the
/// snapshot's remote bookmarks, open-PR head branches).
fn planned_segments<'a>(
    snapshot: &'a RepoSnapshot,
    prs: &RepoPrState,
    parts: crate::stacks::Segments<'a>,
) -> Vec<PlannedSegment<'a>> {
    let mut planned: Vec<_> = parts
        .named
        .into_iter()
        .map(|r| PlannedSegment {
            name: r.bookmark.to_owned(),
            nodes: r.nodes,
            create_at: None,
        })
        .collect();
    if let (Some(bottom), Some(top)) = (parts.tail.first(), parts.tail.last()) {
        let name = crate::naming::derive_branch_name(
            &bottom.description,
            &bottom.change_id,
            snapshot
                .bookmarks
                .iter()
                .map(|b| b.name.as_str())
                .chain(prs.by_branch.keys().map(String::as_str)),
        );
        planned.push(PlannedSegment {
            name,
            create_at: Some(top.id.clone()),
            nodes: parts.tail,
        });
    }
    planned
}

/// The remote position of the local bookmark `name` (`name@origin`), when
/// the remote's branch holds commits the bookmark lacks: a push of the
/// bookmark would drop them from the branch, so nothing here tells the
/// user to push it before they are merged in.
pub(crate) fn remote_holding_unmerged(snapshot: &RepoSnapshot, name: &str) -> Option<String> {
    snapshot
        .bookmarks
        .iter()
        .find(|b| b.is_local && b.name == name && b.remote_has_unmerged)
        .and_then(|b| b.remote.as_ref())
        .map(|remote| format!("{name}@{remote}"))
}

/// Build the submission plan for the stack under `head`: walk the
/// snapshot graph from the head down first parents to the immutable
/// base, segment the mutable chain at local non-trunk bookmarks, and
/// compare each segment against the forge's open-PR state — including each
/// existing PR's title/description text and its stack comment, so the plan
/// enumerates every remote write before anything runs and an up-to-date
/// stack still plans nothing.
///
/// A [`SubmitHead::Change`] head whose change carries no bookmark gets
/// one derived from the segment's bottom change description
/// ([`crate::naming`]) and a `CreateBookmark` action ahead of the pushes
/// — nothing is named until the plan is confirmed.
pub fn plan_submit(
    snapshot: &RepoSnapshot,
    prs: &RepoPrState,
    repo: &ForgeRepo,
    head: &SubmitHead,
    comments: &dyn StackCommentSource,
    pr_template: Option<&PrTemplate>,
    options: &SubmitOptions,
) -> Result<SubmitPlan, ForgeError> {
    let service = repo.provider.name();
    let mut options = options.clone();
    if repo.provider != crate::ForgeProvider::GitHub {
        match options.stack {
            StackLink::Link | StackLink::Unlink => {
                return Err(ForgeError::Plan(format!(
                    "GitHub-native stack links are unavailable on {}. \
                     Publish a dependent chain instead.",
                    repo.provider.name()
                )));
            }
            StackLink::LinkNew | StackLink::Follow => options.stack = StackLink::Follow,
        }
    }
    repo.check_remote(snapshot)?;
    crate::remote::check_push(snapshot, &repo.remote)?;
    prs.require_complete()?;
    let chosen = crate::takeover::for_plans(prs, snapshot, Some(&repo.remote));
    let prs = chosen.as_ref();
    let mut parts = crate::stacks::stack_segments(snapshot, prs, head).map_err(ForgeError::Plan)?;
    let mut warnings = std::mem::take(&mut parts.warnings);
    let foreign = parts
        .foreign_base(snapshot, &repo.remote, &prs.by_branch)
        .map_err(ForgeError::Plan)?;
    let mut blockers = Vec::new();
    if let Some(base) = foreign {
        if let (Some(pr), Some(parent)) = (prs.by_branch.get(base), parts.parent) {
            if !crate::land::same_commit(&pr.head_commit, &parent.commit_id) {
                blockers.push(format!(
                    "{base} moved on {service}. Fetch and check the base of this stack before publishing."
                ));
            }
        }
        warnings.push(format!(
            "The bottom pull request targets {base}@{}. Publish leaves that branch alone.",
            repo.remote
        ));
    }
    let planned = if options.per_change {
        series::segments(snapshot, prs, parts, &options.branch_names, &mut warnings)?
    } else {
        if !options.branch_names.is_empty() {
            return Err(ForgeError::Plan(
                "Choose one request per change before naming its branches.".into(),
            ));
        }
        planned_segments(snapshot, prs, parts)
    };
    prs.require_unique_heads(repo, planned.iter().map(|s| s.name.as_str()))?;
    let head_bookmark = planned
        .last()
        .map(|seg| seg.name.clone())
        .expect("a resolved head always yields at least one segment");

    // Compare each segment with the forge state, bottom-up, tracking the
    // effective base: the stack base first, then each live segment's
    // bookmark.
    let mut segments: Vec<SubmitSegment> = Vec::new();
    let mut actions = Vec::new();
    let mut pending = Pending::default();
    let base_branch = foreign.unwrap_or(&snapshot.trunk_bookmark);
    if snapshot.bookmark_conflicted(base_branch) {
        blockers.push(format!(
            "The base bookmark {base_branch} is conflicted. Resolve it before publishing."
        ));
    }
    let mut effective_base = base_branch.to_owned();
    for seg in &planned {
        let name = seg.name.as_str();
        // The derived top segment has no bookmark yet — it reads as
        // local-only: always pushed, always a branch creation.
        let state = match &seg.create_at {
            Some(_) => None,
            None => Some(
                snapshot
                    .bookmarks
                    .iter()
                    .find(|b| b.is_local && b.name == name)
                    .expect("segment bookmarks come from the snapshot"),
            ),
        };
        let bottom = seg.nodes.first().expect("segments are never empty");
        let (title, body) = derive_title_body(&bottom.description, name);
        let pr = prs.by_branch.get(name).cloned();
        let taken_over =
            crate::takeover::taken_over(snapshot, name, pr.as_ref(), Some(&repo.remote));
        let segment = SubmitSegment {
            bookmark: name.to_owned(),
            base: effective_base.clone(),
            change_ids: seg.nodes.iter().map(|n| n.id.clone()).collect(),
            title: title.clone(),
            pr: pr.clone(),
            taken_over: taken_over.clone(),
        };

        if state.is_some() && snapshot.bookmark_conflicted(name) {
            // For a branch that was taken over, a conflict is what a
            // fetch leaves when its author pushed to it again.
            blockers.push(match &taken_over {
                Some(entry) => crate::takeover::conflicted_story(entry),
                None => format!(
                    "bookmark \u{201c}{name}\u{201d} is conflicted; repoint it before \
                     publishing"
                ),
            });
        }

        // An all-empty segment pushes nothing: an empty diff would make
        // GitHub auto-close the PR (jjpr's rule). It still becomes the
        // base below the next segment — and a derived bookmark for it is
        // never created (nothing would publish under it).
        if seg.nodes.iter().all(|n| n.is_empty) {
            // A merge that went cleanly is empty as well, and is not a
            // change with nothing left in it: it is how trunk came into
            // the branch. It is skipped like the rest (the rule is the
            // same), and told as what it is, with the way it does reach
            // the branch: a push of the bookmark, once that push would
            // drop nothing the remote's branch holds.
            let merge = seg.nodes.iter().any(|n| n.parent_count > 1);
            let unmerged = remote_holding_unmerged(snapshot, name);
            warnings.push(match (merge, seg.create_at.is_some()) {
                (true, true) => "the merge on top changes nothing itself, and Publish makes \
                                 no bookmark, push or PR for it; to put it on a branch, move \
                                 that branch's bookmark onto it and push it from Bookmarks"
                    .to_owned(),
                (true, false) => match unmerged {
                    Some(remote) => format!(
                        "the merge under \u{201c}{name}\u{201d} changes nothing itself, and \
                         Publish does not push it; {remote} has commits \u{201c}{name}\u{201d} \
                         lacks, which a push would drop from the branch, so merge {remote} in \
                         before pushing \u{201c}{name}\u{201d} from Bookmarks"
                    ),
                    None => format!(
                        "the merge under \u{201c}{name}\u{201d} changes nothing itself, and \
                         Publish does not push it; push \u{201c}{name}\u{201d} from Bookmarks \
                         (jj git push -b {name}) to put it on the branch"
                    ),
                },
                (false, true) => format!(
                    "every change under \u{201c}{name}\u{201d} is empty; skipping its \
                     bookmark, push, and PR"
                ),
                (false, false) => format!(
                    "every change under \u{201c}{name}\u{201d} is empty; skipping its \
                     push and PR"
                ),
            });
            effective_base = name.to_owned();
            segments.push(segment);
            continue;
        }

        let needs_push = state.is_none_or(|s| s.sync != SyncState::Synced || s.remote.is_none());
        if needs_push {
            // Only commits that would land on the remote need to be
            // presentable — the same checks the push itself enforces,
            // surfaced at plan time so the panel can say so.
            for node in &seg.nodes {
                let change = &node.change_id;
                if node.description.is_empty() {
                    blockers.push(format!("{change} has no description; describe it first"));
                }
                if node.has_conflict {
                    blockers.push(format!("{change} has conflicts; resolve them first"));
                }
                // Not when the other copies are only what someone else's
                // branch still has of an earlier version: nothing here
                // can abandon those, and pushing this one is how the
                // change moves on. The warning about their pull request
                // says the rest.
                if node.diverged_here() {
                    blockers.push(match crate::takeover::came_back_with(snapshot) {
                        Some(hint) => format!(
                            "{change} is divergent; resolve the divergence first. {hint}"
                        ),
                        None => format!("{change} is divergent; resolve the divergence first"),
                    });
                }
            }
            match state.map(|s| s.sync) {
                Some(SyncState::Behind) => warnings.push(format!(
                    "\u{201c}{name}\u{201d} is behind its remote; the push moves the \
                     remote branch backwards"
                )),
                Some(SyncState::Diverged) => warnings.push(format!(
                    "\u{201c}{name}\u{201d} and its remote have diverged; the push \
                     replaces the remote position"
                )),
                _ => {}
            }
            if let Some(change) = &seg.create_at {
                actions.push(SubmitAction::CreateBookmark {
                    bookmark: name.to_owned(),
                    change: change.clone(),
                });
            }
            pending.pushes.push(SubmitAction::Push {
                bookmark: name.to_owned(),
                create: state.is_none_or(|s| s.sync == SyncState::LocalOnly),
            });
        }

        match &pr {
            Some(pr) => {
                if options.draft && !pr.is_draft {
                    warnings.push(format!(
                        "#{} ({name}) is already open for review and stays that way",
                        pr.number
                    ));
                }
                if pr.base_branch != effective_base {
                    pending.rebases.push((
                        pr.number,
                        name.to_owned(),
                        pr.base_branch.clone(),
                        effective_base.clone(),
                    ));
                }

                // Reconcile the PR's title and description against the
                // commit. Skipped for an undescribed bottom change — its
                // expected title is only the bookmark-name fallback, not
                // something to correct the PR toward.
                if !bottom.description.is_empty() {
                    let text = plan_pr_text(
                        &pr.title,
                        pr.body.as_deref().unwrap_or(""),
                        &title,
                        &body,
                    );
                    if let Some(new_body) = text.body.clone() {
                        pending.text_actions.push(SubmitAction::UpdatePrText {
                            number: pr.number,
                            bookmark: name.to_owned(),
                            title: text.title.clone(),
                            body: new_body,
                            seed: text.seed,
                        });
                    }
                    for warning in &text.warnings {
                        let story = match warning {
                            TextWarning::BodyConflict { unfingerprinted: false } => format!(
                                "#{} ({name}): the PR description and the commit description \
                                 both changed since Jiji last wrote it; leaving the PR text alone",
                                pr.number
                            ),
                            TextWarning::BodyConflict { unfingerprinted: true } => format!(
                                "#{} ({name}): the PR description was edited on {service} (or \
                                 predates Jiji's tracking); leaving it alone",
                                pr.number
                            ),
                            TextWarning::TitleConflict => format!(
                                "#{} ({name}): the PR title and the commit's first line both \
                                 changed; leaving the title alone",
                                pr.number
                            ),
                            // Ownership unknown: warn only for one-change
                            // segments — multi-change PRs often carry a
                            // hand-curated title (jjpr's heuristic).
                            TextWarning::TitleDrift => {
                                if seg.nodes.len() != 1 {
                                    continue;
                                }
                                format!(
                                    "#{} ({name}): the PR title (\u{201c}{}\u{201d}) differs \
                                     from the commit (\u{201c}{title}\u{201d}) and Jiji does \
                                     not know which is intended",
                                    pr.number, pr.title
                                )
                            }
                        };
                        warnings.push(story);
                    }
                }
            }
            None => {
                pending.creates.push(SubmitAction::CreatePr {
                    bookmark: name.to_owned(),
                    base: effective_base.clone(),
                    title: title.clone(),
                    // Sentinel-wrapped and fingerprinted from birth, so
                    // later submits can update it without guessing; the
                    // repo's PR template (when trunk carries one) rides
                    // below the managed section as user-space text.
                    body: new_pr_body(&body, &title, pr_template),
                    draft: options.draft,
                });
            }
        }

        pending.live.push((name.to_owned(), pr.clone()));
        effective_base = name.to_owned();
        segments.push(segment);
    }
    let mut plan = SubmitPlan {
        guard: snapshot
            .git_remotes
            .iter()
            .find(|r| r.name == repo.remote)
            .map(|r| SubmitGuard {
                destination: r.clone(),
                operation: snapshot.operations.first().map(|op| op.id.clone()),
            }),
        head_bookmark,
        remote: repo.remote.clone(),
        base_branch: base_branch.to_owned(),
        options,
        segments,
        actions,
        blockers,
        warnings,
        stack_comment_preview: None,
        pr_template_path: pr_template
            .filter(|_| !pending.creates.is_empty())
            .map(|t| t.path.clone()),
    };
    stack::finish(
        &mut plan, snapshot, prs, &planned, foreign, comments, pending,
    )?;
    Ok(plan)
}

/// PR title and body from a change description: first line titles, the
/// rest bodies, with a trailing block of git trailers (`Co-authored-by:`
/// and friends) dropped — commit attribution is not a PR description
/// (jjpr strips the same set).
fn derive_title_body(description: &str, fallback: &str) -> (String, String) {
    let description = description.trim();
    if description.is_empty() {
        return (fallback.to_owned(), String::new());
    }
    let title = description.lines().next().unwrap_or(fallback).to_owned();
    let body = strip_trailers(description[title.len()..].trim());
    (title, body)
}

const TRAILER_KEYS: &[&str] = &[
    "co-authored-by",
    "co-developed-by",
    "signed-off-by",
    "helped-by",
    "reviewed-by",
    "acked-by",
    "tested-by",
    "reported-by",
    "suggested-by",
    "change-id",
];

/// Drop a trailing block of recognized git trailers (and the blank lines
/// around it). A trailer mid-body, or any non-trailer line, stops the scan.
fn strip_trailers(body: &str) -> String {
    let lines: Vec<&str> = body.lines().collect();
    let mut end = lines.len();
    while end > 0 {
        let line = lines[end - 1].trim();
        if line.is_empty() {
            end -= 1;
            continue;
        }
        let is_trailer = line.split_once(':').is_some_and(|(key, value)| {
            !value.trim().is_empty()
                && TRAILER_KEYS.contains(&key.trim().to_ascii_lowercase().as_str())
        });
        if is_trailer {
            end -= 1;
        } else {
            break;
        }
    }
    lines[..end].join("\n").trim_end().to_owned()
}

/// Run a plan, step by step in the order it lists them (see
/// [`plan_submit`] for why that order): derived bookmark creations, the
/// stack dissolved if it changes shape, parking retargets, one batched
/// push, PR creations bottom-up, the final retargets, text updates, stack
/// comments, and the link as a GitHub stack. The first failure stops
/// execution — later steps report as skipped rather than running against
/// a half-updated remote. A plan with blockers refuses to run at all.
///
/// Stack-comment steps re-read and re-render at execution time (the
/// read-merge-write jjpr does): PRs created moments earlier now have real
/// numbers and links, and a comment that already reads right is left
/// untouched rather than edited to an identical body.
pub fn execute_submit(
    plan: &SubmitPlan,
    vcs: &dyn SubmitVcs,
    forge: &dyn SubmitForge,
) -> Result<SubmitOutcome, ForgeError> {
    if !plan.blockers.is_empty() {
        return Err(ForgeError::Plan(format!(
            "the plan has blockers: {}",
            plan.blockers.join("; ")
        )));
    }
    let guard = plan
        .guard
        .as_ref()
        .filter(|g| g.destination.name == plan.remote)
        .ok_or_else(|| {
            ForgeError::Plan("Refresh the publish plan to confirm the destination.".into())
        })?;
    let mut operation = guard.operation.clone();
    let mut steps: Vec<SubmitStep> = plan
        .actions
        .iter()
        .map(|action| SubmitStep {
            action: action.clone(),
            status: SubmitStepStatus::Skipped,
            detail: None,
            pr: None,
        })
        .collect();
    let mut failed = false;
    // PRs opened by this run, for the steps that follow them.
    let mut created: std::collections::HashMap<String, PrSummary> =
        std::collections::HashMap::new();

    let mut index = 0;
    while index < steps.len() && !failed {
        if matches!(steps[index].action, SubmitAction::CreateBookmark { .. }) {
            let targets: Vec<_> = steps[index..]
                .iter()
                .map_while(|step| match &step.action {
                    SubmitAction::CreateBookmark { bookmark, change } => {
                        Some((bookmark.clone(), change.clone()))
                    }
                    _ => None,
                })
                .collect();
            let (status, detail) = match vcs.create_batch(&targets, operation.as_deref()) {
                Ok((summary, next)) => {
                    operation = next;
                    (SubmitStepStatus::Done, summary)
                }
                Err(err) => {
                    failed = true;
                    (SubmitStepStatus::Failed, err.to_string())
                }
            };
            for step in &mut steps[index..index + targets.len()] {
                step.status = status;
                step.detail = Some(detail.clone());
            }
            index += targets.len();
            continue;
        }
        // The batched push: every push action succeeds or fails as one
        // operation, exactly like `jj git push -b a -b b`. The plan lists
        // its pushes together.
        if matches!(steps[index].action, SubmitAction::Push { .. }) {
            let run = steps[index..]
                .iter()
                .take_while(|step| matches!(step.action, SubmitAction::Push { .. }))
                .count();
            let names: Vec<String> = steps[index..index + run]
                .iter()
                .map(|step| match &step.action {
                    SubmitAction::Push { bookmark, .. } => bookmark.clone(),
                    _ => unreachable!(),
                })
                .collect();
            let (status, detail) =
                match vcs.push_confirmed(&names, &guard.destination, operation.as_deref()) {
                    Ok(summary) => (SubmitStepStatus::Done, summary),
                    Err(BackendError::StalePreview) if index > 0 => {
                        failed = true;
                        (
                            SubmitStepStatus::Failed,
                            "The repository changed during Publish. Completed steps still apply. \
                             Refresh and review the remaining steps before publishing again."
                                .into(),
                        )
                    }
                    Err(err) => {
                        failed = true;
                        // The lease held: when the branch that had moved is one
                        // that was taken over, its author pushed to it again.
                        let taken: Vec<TakenOver> = plan
                            .segments
                            .iter()
                            .filter_map(|segment| segment.taken_over.clone())
                            .collect();
                        let refusal = err.to_string();
                        let detail = match crate::takeover::pushed_to_again(
                            &refusal,
                            &taken,
                            "publish again",
                        ) {
                            Some(story) => format!("{refusal}. {story}"),
                            None => refusal,
                        };
                        (SubmitStepStatus::Failed, detail)
                    }
                };
            for step in &mut steps[index..index + run] {
                step.status = status;
                step.detail = Some(detail.clone());
            }
            index += run;
            continue;
        }

        let step = &mut steps[index];
        let result: Result<(String, Option<PrSummary>), ForgeError> = match &step.action {
            SubmitAction::Push { .. } => unreachable!("pushes run as one batch above"),
            SubmitAction::CreateBookmark { .. } => unreachable!("bookmarks run as one batch above"),
            SubmitAction::CreatePr {
                bookmark,
                base,
                title,
                body,
                draft,
            } => forge.create_pr(title, body, bookmark, base, *draft).map(|pr| {
                created.insert(bookmark.clone(), pr.clone());
                let kind = if *draft { "draft " } else { "" };
                (format!("Opened {kind}#{} for {bookmark}", pr.number), Some(pr))
            }),
            SubmitAction::RetargetPr {
                number,
                bookmark,
                from_base,
                to_base,
            } => forge.update_pr_base(*number, to_base).map(|()| {
                (
                    format!("Retargeted #{number} ({bookmark}) from {from_base} to {to_base}"),
                    None,
                )
            }),
            SubmitAction::UpdatePrText {
                number,
                bookmark,
                title,
                body,
                seed,
            } => forge.update_pr_text(*number, title.as_deref(), body).map(|()| {
                let story = if *seed {
                    format!("Recorded Jiji's description fingerprints on #{number}")
                } else if title.is_some() {
                    format!("Updated #{number}'s title and description from {bookmark}")
                } else {
                    format!("Updated #{number}'s description from {bookmark}")
                };
                (story, None)
            }),
            SubmitAction::SyncStackComment { bookmark, number, .. } => {
                sync_stack_comment(plan, forge, &created, bookmark, *number)
                    .map(|story| (story, None))
            }
            SubmitAction::Unstack { stack, .. } => forge.unstack(*stack).and_then(|kept| {
                if kept.is_empty() {
                    return Ok((
                        format!(
                            "Dissolved GitHub stack {stack}; its pull requests are a plain chain"
                        ),
                        None,
                    ));
                }
                // The steps after this one need every pull request out
                // of the stack. One GitHub would not let go (it documents
                // a pull request queued to merge) stops them.
                Err(ForgeError::Api(format!(
                    "GitHub kept {} in stack {stack} and took the rest out — a pull \
                     request queued to merge cannot leave its stack; publish again once \
                     it has merged or left the queue",
                    crate::pr::number_list(kept)
                )))
            }),
            SubmitAction::LinkStack {
                bookmarks,
                onto,
                above,
            } => match link_stack(plan, forge, &created, bookmarks, *onto, above) {
                // Linked because a setting says to, not because this
                // publish was asked: a repository without GitHub stacks
                // keeps its plain chain, and that is not a failure.
                Err(ForgeError::NoStacks(why)) if plan.options.stack == StackLink::LinkNew => {
                    Ok((format!("{why}; the pull requests stay a plain chain"), None))
                }
                other => other.map(|story| (story, None)),
            },
        };
        match result {
            Ok((detail, pr)) => {
                step.status = SubmitStepStatus::Done;
                step.detail = Some(detail);
                step.pr = pr;
            }
            Err(err) => {
                step.status = SubmitStepStatus::Failed;
                step.detail = Some(err.to_string());
                failed = true;
            }
        }
        index += 1;
    }

    if failed {
        // What a stop in the middle left behind on GitHub, told where the
        // failure is told.
        let notes = unfinished(&steps);
        if let Some(step) = steps
            .iter_mut()
            .find(|step| step.status == SubmitStepStatus::Failed)
        {
            for note in notes {
                let detail = step.detail.get_or_insert_with(String::new);
                detail.push_str(" — ");
                detail.push_str(&note);
            }
        }
    }

    Ok(SubmitOutcome { steps, failed })
}

/// What a publish that stopped part-way left for the next one: pull
/// requests parked on trunk and not pointed back, and a GitHub stack
/// dissolved and not linked again. Both are finished by publishing again,
/// and each has something the user should know meanwhile.
fn unfinished(steps: &[SubmitStep]) -> Vec<String> {
    let done = |step: &SubmitStep| step.status == SubmitStepStatus::Done;
    let mut notes: Vec<String> = Vec::new();

    let parked: Vec<_> = steps
        .iter()
        .enumerate()
        .filter_map(|(at, step)| match &step.action {
            SubmitAction::RetargetPr {
                number,
                from_base,
                to_base,
                ..
            } if done(step) && from_base != to_base => {
                // Parked, with the retarget that points it back still to
                // run. One whose new base is trunk is where it belongs.
                steps[at + 1..]
                    .iter()
                    .any(|later| {
                        !done(later)
                            && matches!(
                                &later.action,
                                SubmitAction::RetargetPr { number: n, .. } if n == number
                            )
                    })
                    .then_some((*number, to_base.as_str()))
            }
            _ => None,
        })
        .collect();
    if let Some((_, trunk)) = parked.first() {
        notes.push(format!(
            "{} {} left pointing at \u{201c}{trunk}\u{201d}, where {} everything below \
             as well: publish again to finish, and do not merge {} until then",
            crate::pr::number_list(parked.iter().map(|(n, _)| *n)),
            if parked.len() == 1 { "is" } else { "are" },
            if parked.len() == 1 { "it shows" } else { "they show" },
            if parked.len() == 1 { "it" } else { "them" },
        ));
    }

    let relinks = steps
        .iter()
        .any(|step| matches!(step.action, SubmitAction::LinkStack { .. }));
    let relinked = steps
        .iter()
        .any(|step| matches!(step.action, SubmitAction::LinkStack { .. }) && done(step));
    let dissolved: Vec<u64> = steps
        .iter()
        .filter_map(|step| match step.action {
            SubmitAction::Unstack { stack, .. } if done(step) => Some(stack),
            _ => None,
        })
        .collect();
    if relinks && !relinked && !dissolved.is_empty() {
        notes.push(format!(
            "GitHub stack {} was dissolved for this publish and is not linked again: \
             its pull requests are a plain chain until a publish that asks for the \
             GitHub stack (--stack) goes through",
            crate::pr::number_list(dissolved).replace('#', "")
        ));
    }
    notes
}

/// One link step: the pull requests behind `bookmarks` (existing, or
/// opened earlier in this run), bottom first, then the ones `above` them,
/// as a new GitHub stack or on top of stack `onto`.
fn link_stack(
    plan: &SubmitPlan,
    forge: &dyn SubmitForge,
    created: &std::collections::HashMap<String, PrSummary>,
    bookmarks: &[String],
    onto: Option<u64>,
    above: &[u64],
) -> Result<String, ForgeError> {
    let mut numbers: Vec<u64> = bookmarks
        .iter()
        .map(|bookmark| {
            plan.segments
                .iter()
                .find(|segment| segment.bookmark == *bookmark)
                .and_then(|segment| segment.pr.as_ref())
                .or_else(|| created.get(bookmark))
                .map(|pr| pr.number)
                .ok_or_else(|| {
                    ForgeError::Plan(format!(
                        "no pull request exists for \u{201c}{bookmark}\u{201d} to link"
                    ))
                })
        })
        .collect::<Result<_, _>>()?;
    numbers.extend_from_slice(above);
    let list = crate::pr::number_list(&numbers);
    match onto {
        Some(stack) => {
            forge.add_to_stack(stack, &numbers)?;
            Ok(format!("Added {list} to GitHub stack {stack}"))
        }
        None => {
            let stack = forge.create_stack(&numbers)?;
            Ok(format!("Linked {list} as GitHub stack {stack}"))
        }
    }
}

fn comment_body(entries: &[StackEntry], existing: &ExistingComment, bookmark: &str) -> String {
    let previous = parse_stack_data(&existing.body);
    let fossils = inherit_fossils(previous.as_ref(), entries);
    render_stack_comment(entries, &fossils, Some(bookmark))
}

/// One comment step: resolve the PR (planned number or just created),
/// re-read its existing comment, merge fossils, render, and write only
/// when the text actually changes.
fn sync_stack_comment(
    plan: &SubmitPlan,
    forge: &dyn SubmitForge,
    created: &std::collections::HashMap<String, PrSummary>,
    bookmark: &str,
    number: Option<u64>,
) -> Result<String, ForgeError> {
    let number = number
        .or_else(|| created.get(bookmark).map(|pr| pr.number))
        .ok_or_else(|| {
            ForgeError::Plan(format!(
                "no pull request exists for \u{201c}{bookmark}\u{201d} to comment on"
            ))
        })?;
    // The live stack as it stands after the steps above: the plan's
    // segments that have a PR, links filled in from this run's creations.
    let entries: Vec<StackEntry> = plan
        .segments
        .iter()
        .filter_map(|segment| {
            let pr = segment
                .pr
                .as_ref()
                .or_else(|| created.get(&segment.bookmark))?;
            Some(StackEntry {
                bookmark: segment.bookmark.clone(),
                number: Some(pr.number),
                url: Some(pr.url.clone()),
            })
        })
        .collect();
    if let Some(existing) = forge.stack_comment(number)? {
        let body = comment_body(&entries, &existing, bookmark);
        if existing.body == body {
            return Ok(format!(
                "The stack comment on #{number} already reads right"
            ));
        }
        forge.update_comment(existing.id, &body)?;
        Ok(format!("Updated the stack comment on #{number}"))
    } else {
        forge.create_comment(number, &render_stack_comment(&entries, &[], Some(bookmark)))?;
        Ok(format!("Posted the stack comment on #{number}"))
    }
}

#[cfg(test)]
mod tests;
