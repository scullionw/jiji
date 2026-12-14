use super::*;
use crate::test_support::{
    bookmark, forge_repo, merged_pr, node, open_pr, pr_state, ready_state, snapshot,
};
use jiji_core::snapshot::{GraphNode, NodeKind};
use serde_json::json;
use std::cell::RefCell;
use std::collections::HashMap;

/// Seat `position` of `size` in GitHub stack 90 on main.
fn seat(position: u32, size: u32) -> Option<StackSeat> {
    Some(StackSeat {
        number: 90,
        position,
        size,
        base: "main".into(),
    })
}

fn opts() -> LandOptions {
    LandOptions::default()
}

/// main(m) ── a1 ── a2 (auth, synced) ── b1 (profile, ahead, @).
fn land_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a2"], &["profile"]),
            node("a2", "auth: sessions", NodeKind::Mutable, &["a1"], &["auth"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Ahead, false),
        ],
    )
}

type AutomationCall = (String, MergeMethod, String, Option<String>, Option<String>);

#[derive(Default)]
struct StubLandForge {
    merged: HashMap<String, PrSummary>,
    states: HashMap<u64, PrLandState>,
    merge_fails: bool,
    merged_despite_error: bool,
    /// Set by `mark_ready`: later state answers drop the draft flag,
    /// the way GitHub reflects the promotion.
    promoted: RefCell<bool>,
    calls: RefCell<Vec<String>>,
    automation_calls: RefCell<Vec<AutomationCall>>,
    enqueue_calls: RefCell<Vec<(String, String)>>,
    /// PRs a merge call landed in this run, with the commit GitHub
    /// names for each: later state answers read merged, as GitHub's do.
    landed: RefCell<HashMap<u64, String>>,
    /// What a stacked merge takes with it: the PR asked for, then the
    /// ones below it.
    stack_below: HashMap<u64, Vec<u64>>,
    /// `await_restack` answers that GitHub never moved the branch.
    restack_stalls: bool,
    /// `await_restack` answers that GitHub called the branch
    /// conflicting and left it.
    restack_conflicts: bool,
    /// A stacked merge answers that the pull request sits in the
    /// merge queue, and merges nothing.
    answers_enqueued: bool,
    /// Bases changed by `update_pr_base`: later state answers carry
    /// them, as GitHub's do.
    retargeted: RefCell<HashMap<u64, String>>,
    /// Pull requests whose stack is dissolved after that many looks
    /// at them: later answers have no seat, and nothing else differs.
    dissolved_after: HashMap<u64, usize>,
    /// Open pull requests as GitHub lists them by base branch: what
    /// the cleanup asks before it deletes a branch. A retarget made
    /// through this stub moves one, as on GitHub.
    open_by_base: RefCell<Vec<PrSummary>>,
    /// Retargets GitHub refuses, by pull request number.
    retarget_refused: Vec<u64>,
}

impl LandForge for StubLandForge {
    fn find_merged_pr(&self, branch: &str) -> Result<Option<PrSummary>, ForgeError> {
        self.calls.borrow_mut().push(format!("find_merged:{branch}"));
        Ok(self.merged.get(branch).cloned())
    }
    fn pr_land_state(&self, number: u64, _base: &str) -> Result<PrLandState, ForgeError> {
        self.calls.borrow_mut().push(format!("land_state:{number}"));
        // A PR that merged before the run answers as GitHub does for
        // one: merged, with the commit it landed as.
        let recognized = self.merged.values().find(|pr| pr.number == number).map(|pr| {
            PrLandState {
                state: PrState::Merged,
                base_branch: pr.base_branch.clone(),
                head_commit: pr.head_commit.clone(),
                merge_commit: pr.merge_commit.clone(),
                stack: pr.stack.clone(),
                ..ready_state()
            }
        });
        let mut state = self
            .states
            .get(&number)
            .cloned()
            .or(recognized)
            .ok_or_else(|| ForgeError::Api(format!("no stub state for #{number}")))?;
        if self.merged_despite_error && self.calls.borrow().len() > 2 {
            state.state = PrState::Merged;
            state.merge_commit = Some(format!("landed{number}"));
        }
        if let Some(commit) = self.landed.borrow().get(&number) {
            state.state = PrState::Merged;
            state.merge_commit = Some(commit.clone());
        }
        if *self.promoted.borrow() {
            state.is_draft = false;
        }
        if let Some(base) = self.retargeted.borrow().get(&number) {
            state.base_branch = base.clone();
        }
        if let Some(looks) = self.dissolved_after.get(&number) {
            let looked = self
                .calls
                .borrow()
                .iter()
                .filter(|c| **c == format!("land_state:{number}"))
                .count();
            if looked > *looks {
                state.stack = None;
            }
        }
        Ok(state)
    }
    fn merge_pr(
        &self,
        number: u64,
        method: MergeMethod,
        _expected_head: &str,
        _commit_title: Option<&str>,
        _commit_message: Option<&str>,
    ) -> Result<(), ForgeError> {
        self.calls
            .borrow_mut()
            .push(format!("merge:{number}:{}", method.rest_name()));
        if self.merge_fails || self.merged_despite_error {
            Err(ForgeError::Api("HTTP 405: merge refused".into()))
        } else {
            self.landed
                .borrow_mut()
                .insert(number, format!("landed{number}"));
            Ok(())
        }
    }
    fn enable_auto_merge(
        &self,
        node_id: &str,
        method: MergeMethod,
        expected_head: &str,
        commit_title: Option<&str>,
        commit_message: Option<&str>,
    ) -> Result<(), ForgeError> {
        self.calls
            .borrow_mut()
            .push(format!("auto_merge:{node_id}:{}", method.rest_name()));
        self.automation_calls.borrow_mut().push((
            node_id.to_owned(),
            method,
            expected_head.to_owned(),
            commit_title.map(str::to_owned),
            commit_message.map(str::to_owned),
        ));
        Ok(())
    }
    fn enqueue_pr(&self, node_id: &str, expected_head: &str) -> Result<(), ForgeError> {
        self.calls.borrow_mut().push(format!("enqueue:{node_id}"));
        self.enqueue_calls
            .borrow_mut()
            .push((node_id.to_owned(), expected_head.to_owned()));
        Ok(())
    }
    fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError> {
        if self.retarget_refused.contains(&number) {
            return Err(ForgeError::Api("HTTP 422: the base cannot be changed".into()));
        }
        self.calls
            .borrow_mut()
            .push(format!("retarget:{number}:{base}"));
        self.retargeted.borrow_mut().insert(number, base.to_owned());
        for pr in self.open_by_base.borrow_mut().iter_mut() {
            if pr.number == number {
                pr.base_branch = base.to_owned();
            }
        }
        Ok(())
    }
    fn open_prs_based_on(&self, base: &str) -> Result<Vec<PrSummary>, ForgeError> {
        // Not put in `calls`: it is a question, and the tests that
        // read `calls` read what was done.
        Ok(self
            .open_by_base
            .borrow()
            .iter()
            .filter(|pr| pr.base_branch == base)
            .cloned()
            .collect())
    }
    fn mark_ready(&self, node_id: &str) -> Result<(), ForgeError> {
        self.calls.borrow_mut().push(format!("mark_ready:{node_id}"));
        *self.promoted.borrow_mut() = true;
        Ok(())
    }
    fn merge_stacked(
        &self,
        number: u64,
        method: MergeMethod,
        _expected_head: &str,
        _commit_title: Option<&str>,
        _commit_message: Option<&str>,
        bypass: bool,
    ) -> Result<AsyncMerge, ForgeError> {
        self.calls.borrow_mut().push(format!(
            "merge_stacked:{number}:{}{}",
            method.rest_name(),
            if bypass { ":bypass" } else { "" }
        ));
        // As GitHub declines a stacked merge: "failed", with its reason.
        if self.merge_fails {
            return Err(ForgeError::MergeFailed {
                number,
                reason: "Required status check \"test\" is expected.".into(),
            });
        }
        if self.answers_enqueued {
            return Ok(AsyncMerge::Enqueued);
        }
        // GitHub lands everything below the one asked for with it.
        let mut landed = self.landed.borrow_mut();
        landed.insert(number, format!("landed{number}"));
        for below in self.stack_below.get(&number).into_iter().flatten() {
            landed.insert(*below, format!("landed{below}"));
        }
        Ok(AsyncMerge::Merged {
            commit: format!("landed{number}"),
        })
    }
    fn enqueue_stacked(
        &self,
        number: u64,
        _expected_head: &str,
    ) -> Result<AsyncMerge, ForgeError> {
        self.calls.borrow_mut().push(format!("enqueue_stacked:{number}"));
        Ok(AsyncMerge::Enqueued)
    }
    fn await_restack(&self, number: u64, from_head: &str) -> Result<Restack, ForgeError> {
        self.calls
            .borrow_mut()
            .push(format!("await_restack:{number}:{from_head}"));
        Ok(if self.restack_conflicts {
            Restack::Conflicting
        } else if self.restack_stalls {
            Restack::Unmoved
        } else {
            Restack::Rebased
        })
    }
}

struct StubVcs {
    /// The repository after the fetch. An abandon changes it the way
    /// jj does: the commits go, and everything above them is
    /// rewritten onto what was below.
    post: RefCell<RepoSnapshot>,
    calls: RefCell<Vec<String>>,
    /// What the repository says of a landing commit; one it has no
    /// answer for is on trunk and holds the changes.
    landings: HashMap<String, LandedCheck>,
    /// Every landing check asked: `landing:bottom..top`.
    asked: RefCell<Vec<String>>,
    /// The pull request head each of those checks was given.
    heads: RefCell<Vec<String>>,
    /// The abandon refuses, as the backend does when one of the
    /// commits was rewritten since.
    abandon_refuses: bool,
    /// Commits of bookmark targets the snapshot does not draw (it
    /// draws nothing inside trunk's history that no mutable change
    /// sits on), by node id. The backend knows them all the same.
    undrawn: HashMap<String, String>,
    /// Every trunk rebase asked for: `root@remote off commit,commit`.
    rebased_off: RefCell<Vec<String>>,
    /// The remote each landing check named.
    remotes: RefCell<Vec<String>>,
    /// The trunk branch every check and trunk rebase named.
    trunks: RefCell<Vec<String>>,
    /// What the repository says of landing one at a time against
    /// the tip, and every question asked: `bottom..first_top..tip`.
    tip: TipCheck,
    tip_asked: RefCell<Vec<String>>,
    /// The sweep answers this and abandons nothing, as the backend
    /// does when someone else's branch still sits on the commits.
    abandon_leaves: Option<String>,
    /// The branches that are no bookmarks here and still have the
    /// landed commits in their history.
    resting: Vec<String>,
    /// Branches whose deletion the remote refuses to take from here,
    /// as it does when the branch is no longer where the last fetch
    /// left it.
    refuses_deletion: Vec<String>,
    /// Branches a fetch finds gone from the remote: GitHub deleted
    /// them itself after the merge.
    gone_at_fetch: Vec<String>,
}

impl StubVcs {
    fn new(post: RepoSnapshot) -> Self {
        Self {
            post: RefCell::new(post),
            calls: RefCell::new(vec![]),
            landings: HashMap::new(),
            asked: RefCell::new(vec![]),
            heads: RefCell::new(vec![]),
            abandon_refuses: false,
            undrawn: HashMap::new(),
            rebased_off: RefCell::new(vec![]),
            remotes: RefCell::new(vec![]),
            trunks: RefCell::new(vec![]),
            tip: TipCheck::Same,
            tip_asked: RefCell::new(vec![]),
            abandon_leaves: None,
            resting: Vec::new(),
            refuses_deletion: Vec::new(),
            gone_at_fetch: Vec::new(),
        }
    }

    fn knowing(mut self, target: &str, commit: &str) -> Self {
        self.undrawn.insert(target.to_owned(), commit.to_owned());
        self
    }

    fn saying(mut self, landing: &str, check: LandedCheck) -> Self {
        self.landings.insert(landing.to_owned(), check);
        self
    }
}

/// The repository as planning asks it: every merge GitHub reports is
/// on trunk and holds its changes.
fn at_plan() -> StubVcs {
    StubVcs::new(land_snapshot())
}

impl LandVcs for StubVcs {
    fn git_fetch(&self, remote: &str) -> Result<String, BackendError> {
        self.calls.borrow_mut().push(format!("fetch:{remote}"));
        // A branch that is gone from the remote and is no bookmark
        // here any more is pruned.
        self.post
            .borrow_mut()
            .bookmarks
            .retain(|b| b.is_local || !self.gone_at_fetch.contains(&b.name));
        Ok("Fetched from origin".into())
    }
    fn snapshot(&self) -> Result<RepoSnapshot, BackendError> {
        Ok(self.post.borrow().clone())
    }
    fn rebase_onto_trunk(
        &self,
        remote: &str,
        trunk: &str,
        root_change: &str,
        landed: &[String],
    ) -> Result<String, BackendError> {
        self.trunks.borrow_mut().push(trunk.to_owned());
        self.rebased_off
            .borrow_mut()
            .push(format!("{root_change}@{remote} off {}", landed.join(",")));
        // As the backend answers a chain that already sits on trunk:
        // plainly, and without recording anything.
        let mut post = self.post.borrow_mut();
        let trunk = post.bookmarks.iter().find(|b| b.is_trunk).map(|b| b.target.clone());
        let on_trunk = post
            .nodes
            .iter()
            .find(|n| n.id == root_change)
            .is_some_and(|n| n.parents.len() == 1 && trunk.as_ref() == Some(&n.parents[0]));
        if on_trunk {
            return Ok(format!("{root_change} is already on main"));
        }
        self.calls.borrow_mut().push(format!("rebase:{root_change}"));
        // The chain leaves what it sat on. (Its commit ids stay as
        // the fixture has them: the ids a push of the rebase gave.)
        if let (Some(trunk), Some(root)) =
            (trunk, post.nodes.iter_mut().find(|n| n.id == root_change))
        {
            root.parents = vec![trunk];
        }
        Ok(format!("Rebased {root_change} onto main"))
    }
    fn push_bookmarks(
        &self,
        bookmarks: &[String],
        remote: &str,
    ) -> Result<String, BackendError> {
        self.calls
            .borrow_mut()
            .push(format!("push:{}:{remote}", bookmarks.join(",")));
        if let [only] = bookmarks {
            if self.refuses_deletion.contains(only) {
                return Err(BackendError::MutationFailed(format!(
                    "{only} moved on the remote since the last fetch; fetch, reconcile, \
                     and push again"
                )));
            }
        }
        Ok("Pushed".into())
    }
    fn delete_bookmark_at(&self, name: &str, commit: &str) -> Result<String, BackendError> {
        // The backend's own comparison, against the snapshot this
        // stub stands for.
        let post = self.post.borrow();
        let at = post
            .bookmarks
            .iter()
            .find(|b| b.name == name && b.is_local)
            .and_then(|b| {
                post.nodes
                    .iter()
                    .find(|n| n.id == b.target)
                    .map(|n| n.commit_id.clone())
                    .or_else(|| self.undrawn.get(&b.target).cloned())
            })
            .unwrap_or_default();
        // (The backend resolves a prefix to its one commit; here one
        // id being a prefix of the other stands for that.)
        if at.is_empty() || !(at.starts_with(commit) || commit.starts_with(&at)) {
            return Err(BackendError::MutationFailed(format!(
                "bookmark \u{201c}{name}\u{201d} no longer points at {commit}; it was left in place"
            )));
        }
        drop(post);
        self.calls.borrow_mut().push(format!("delete:{name}"));
        let mut post = self.post.borrow_mut();
        if self.refuses_deletion.iter().any(|refused| refused == name) {
            // Still a branch of the remote, as far as this
            // repository knows, until a push deletes it or a fetch
            // finds it gone.
            for bookmark in post.bookmarks.iter_mut().filter(|b| b.name == name) {
                bookmark.is_local = false;
            }
        } else {
            post.bookmarks.retain(|b| !(b.name == name && b.is_local));
        }
        for node in post.nodes.iter_mut() {
            node.bookmarks.retain(|b| b != name);
        }
        Ok(format!("Deleted {name}"))
    }
    fn resting_on(&self, _commits: &[String]) -> Result<Vec<String>, BackendError> {
        Ok(self.resting.clone())
    }
    fn abandon_changes(&self, commits: &[String]) -> Result<String, BackendError> {
        if self.abandon_refuses {
            return Err(BackendError::MutationFailed(format!(
                "commit {} has been rewritten; refresh and try again",
                commits[0]
            )));
        }
        if let Some(left) = &self.abandon_leaves {
            return Ok(left.clone());
        }
        self.calls
            .borrow_mut()
            .push(format!("abandon:{}", commits.join(",")));
        // The commits go; every mutable change above one of them is
        // rebased onto what was below, which makes it another commit.
        let mut post = self.post.borrow_mut();
        let gone: Vec<(String, Vec<String>)> = post
            .nodes
            .iter()
            .filter(|n| commits.contains(&n.commit_id))
            .map(|n| (n.id.clone(), n.parents.clone()))
            .collect();
        post.nodes.retain(|n| !gone.iter().any(|(id, _)| *id == n.id));
        let mut moved: Vec<String> = gone.iter().map(|(id, _)| id.clone()).collect();
        // Nodes are listed children first: walk up from the bottom.
        for at in (0..post.nodes.len()).rev() {
            let node = &mut post.nodes[at];
            if node.kind == NodeKind::Immutable
                || !node.parents.iter().any(|p| moved.contains(p))
            {
                continue;
            }
            for parent in node.parents.iter_mut() {
                // Past every abandoned parent, to what was below it.
                while let Some((_, below)) = gone.iter().find(|(id, _)| id == parent) {
                    *parent = below.first().cloned().unwrap_or_default();
                }
            }
            node.commit_id = format!("rewritten-{}", node.commit_id);
            moved.push(node.id.clone());
        }
        Ok("Abandoned".into())
    }
    fn lands_as_tip(
        &self,
        _remote: &str,
        trunk: &str,
        bottom: &str,
        first_top: &str,
        tip: &str,
    ) -> Result<TipCheck, BackendError> {
        self.trunks.borrow_mut().push(trunk.to_owned());
        self.tip_asked
            .borrow_mut()
            .push(format!("{bottom}..{first_top}..{tip}"));
        Ok(self.tip.clone())
    }
    fn landed(
        &self,
        remote: &str,
        trunk: &str,
        landing: &str,
        head: &str,
        bottom: &str,
        top: &str,
    ) -> Result<LandedCheck, BackendError> {
        self.trunks.borrow_mut().push(trunk.to_owned());
        self.remotes.borrow_mut().push(remote.to_owned());
        self.heads.borrow_mut().push(head.to_owned());
        self.asked
            .borrow_mut()
            .push(format!("{landing}:{bottom}..{top}"));
        Ok(self
            .landings
            .get(landing)
            .cloned()
            .unwrap_or(LandedCheck::Landed))
    }
}

#[test]
fn a_conflicted_bookmark_blocks_even_if_one_target_matches_the_remote() {
    let mut snap = land_snapshot();
    snap.conflicts
        .push(jiji_core::snapshot::ConflictItem::bookmark("auth", vec![]));
    let prs = pr_state(vec![open_pr(1, "auth", "main")], false);
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    let plan = plan_land(
        &snap,
        &prs,
        &forge_repo(),
        "auth",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert!(plan
        .blockers
        .iter()
        .any(|b| b.message.contains("conflicted")));
    assert!(execute_land(&plan, &at_plan(), &forge).is_err());
}

#[test]
fn a_shared_gitlab_head_never_guesses_which_target_to_land_or_mark_ready() {
    let mut snap = land_snapshot();
    let url = "https://gitlab.com/o/r";
    snap.git_remotes[0] = jiji_core::snapshot::GitRemote::new("origin", url);
    let repo = crate::parse_forge_url("origin", url).unwrap();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(2, "auth", "stable")],
        false,
    );
    let forge = StubLandForge::default();
    let error = plan_land(&snap, &prs, &repo, "auth", &forge, &at_plan(), &opts()).unwrap_err();
    assert!(error.to_string().contains("More than one"));
    assert!(forge.calls.borrow().is_empty());
    let stack = crate::discover_stacks(&snap, Some(&prs))
        .into_iter()
        .find_map(|s| s.through_bookmark("auth"))
        .unwrap();
    let plan = crate::plan_readiness(&stack, crate::PrReadiness::Draft);
    assert!(plan.check_heads(&repo, &prs).is_err());
}

#[test]
fn status_can_explain_a_stack_even_when_its_push_destination_is_ambiguous() {
    let mut snap = land_snapshot();
    snap.git_remotes[0].push_url = None;
    let prs = pr_state(vec![open_pr(1, "auth", "main")], false);
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    let repo = forge_repo();
    let plan = plan_land(&snap, &prs, &repo, "auth", &forge, &at_plan(), &opts()).unwrap();
    assert_eq!(plan.segments.len(), 1);
    assert!(plan.blockers.iter().any(|b| b.message.contains("push URL")));
    assert!(execute_land(&plan, &at_plan(), &forge).is_err());
}

#[test]
fn ready_candidate_plans_merge_and_full_reconcile() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());

    let mut second = ready_state();
    second.base_branch = "auth".into();
    forge.states.insert(7, second);
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions,
        vec![
            LandAction::MergePr {
                number: 1,
                bookmark: "auth".into(),
                method: MergeMethod::Squash,
                expected_head: "ca2feedface".into(),
                // The squash commit: PR-title convention on top, the
                // segment's change descriptions as the body.
                commit_title: Some("PR 1 (#1)".into()),
                commit_message: Some("auth: login flow\n\nauth: sessions".into()),
                with: vec![],
                stack: None,
            },
            LandAction::FetchRemote { remote: "origin".into() },
            // The gate: nothing below runs unless main holds a1..a2.
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca1".into(),
                top_commit: "ca2".into(),
            },
            // Retargeted before the rebase and push: the less time #7
            // spends pointing at a branch that has landed, the better.
            LandAction::RetargetPr {
                number: 7,
                bookmark: "profile".into(),
                to_base: "main".into(),
            },
            LandAction::RebaseOntoTrunk {
                root_change: "b1".into(),
                moves: 1,
                off: vec!["ca2".into()],
            },
            LandAction::PushStack { bookmarks: vec!["profile".into()] },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
            // The coda: the next PR up auto-merges once its rebased
            // checks pass.
            LandAction::EnableAutoMerge {
                number: 7,
                bookmark: "profile".into(),
                method: MergeMethod::Squash,
                expected_head: None,
                commit_title: Some("PR 7 (#7)".into()),
                commit_message: Some("profile: avatars".into()),
            },
        ]
    );
    assert_eq!(plan.segments.len(), 2);
    assert_eq!(plan.segments[0].status, LandSegmentStatus::Landing);
    assert_eq!(plan.segments[1].status, LandSegmentStatus::Stacked);
    // Both PRs would be written, so both need a fresh read.
    assert_eq!(
        forge.calls.borrow().as_slice(),
        ["land_state:1", "land_state:7"]
    );
}

/// Someone else's open pull request: `head` into `base`, opened by
/// `author`, with `commit` as its head on GitHub.
fn their_pr(number: u64, head: &str, base: &str, author: &str, commit: &str) -> PrSummary {
    PrSummary {
        author: Some(author.into()),
        head_commit: commit.into(),
        ..open_pr(number, head, base)
    }
}

/// The two-segment stack with two pull requests by other people on
/// it: #8 on the branch that lands, #9 on the top.
fn with_others() -> RepoPrState {
    pr_state(
        vec![
            open_pr(1, "auth", "main"),
            open_pr(7, "profile", "auth"),
            their_pr(9, "their-top", "profile", "kim", "c0ffee09"),
            their_pr(8, "their-mid", "auth", "sam", "c0ffee08"),
        ],
        false,
    )
}

fn their_states(forge: &mut StubLandForge) {
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    forge.states.insert(
        8,
        PrLandState {
            base_branch: "auth".into(),
            head_commit: "c0ffee08".into(),
            ..ready_state()
        },
    );
    forge.states.insert(
        9,
        PrLandState {
            base_branch: "profile".into(),
            head_commit: "c0ffee09".into(),
            ..ready_state()
        },
    );
    *forge.open_by_base.borrow_mut() = with_others().report.prs;
}

/// A pull request someone else opened on the stack is seen through a
/// landing: pointed at trunk before the branch under it is deleted.
/// It is never merged, it is no segment of the plan, and its branch
/// is never pushed to: the plan and the step say what it will show
/// until its author rebases it.
#[test]
fn someone_elses_pull_requests_are_pointed_at_trunk_and_their_branches_left_alone() {
    let snap = land_snapshot();
    let prs = with_others();
    let mut forge = StubLandForge::default();
    their_states(&mut forge);
    let story = |plan: &LandPlan| -> Vec<String> {
        plan.actions
            .iter()
            .map(|action| match action {
                LandAction::MergePr { number, .. } => format!("merge #{number}"),
                LandAction::FetchRemote { .. } => "fetch".into(),
                LandAction::CheckLanded { number, .. } => format!("check #{number}"),
                LandAction::RetargetPr { number, to_base, .. } => {
                    format!("retarget #{number} -> {to_base}")
                }
                LandAction::RetargetOther {
                    number,
                    author,
                    branch,
                    from_base,
                    to_base,
                } => format!(
                    "retarget #{number} by {} ({branch}) {from_base} -> {to_base}",
                    author.as_deref().unwrap_or("?")
                ),
                LandAction::RebaseOntoTrunk { root_change, .. } => {
                    format!("rebase {root_change}")
                }
                LandAction::PushStack { bookmarks } => format!("push {}", bookmarks.join(",")),
                LandAction::CleanupBookmark { bookmark, .. } => format!("clean up {bookmark}"),
                LandAction::AbandonLanded { bookmark, .. } => format!("abandon {bookmark}"),
                LandAction::EnableAutoMerge { number, .. } => format!("auto-merge #{number}"),
                other => format!("{other:?}"),
            })
            .collect()
    };

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    // Theirs are no segments: nothing here lands them.
    assert_eq!(
        plan.segments.iter().map(|s| s.bookmark.as_str()).collect::<Vec<_>>(),
        ["auth", "profile"]
    );
    assert_eq!(
        story(&plan),
        [
            "merge #1",
            "fetch",
            "check #1",
            "retarget #7 -> main",
            // #8 is based on the branch that lands and is deleted:
            // pointed at trunk first, like the stack's own next one.
            // #9 keeps its base, which is still there. Neither branch
            // gets a step: nothing here pushes to them.
            "retarget #8 by sam (their-mid) auth -> main",
            "rebase b1",
            "push profile",
            "clean up auth",
            "abandon auth",
            "auto-merge #7",
        ]
    );
    assert_eq!(
        plan.warnings
            .iter()
            .filter(|w| w.contains("someone else's"))
            .collect::<Vec<_>>(),
        ["#8 by @sam and #9 by @kim rest on this stack and are someone else's: Land never \
          merges them and never pushes to their branches. #8 by @sam is pointed at main \
          before \u{201c}auth\u{201d} is deleted, and then shows the landed commits its \
          branch still carries as its own until its author rebases \
          \u{201c}their-mid\u{201d}. #9 by @kim stays on \u{201c}profile\u{201d}, and shows \
          the commits this run replaces there as its own until its author rebases \
          \u{201c}their-top\u{201d}. To spare their authors that, take them over first \
          (take-over 8, take-over 9): each is then rebased and landed from here, like a \
          pull request of your own. Or link the chain as a GitHub stack before landing \
          (publish --stack takes #9 by @kim in, on top): GitHub then rebases its branch \
          itself after each merge below it"]
    );

    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let did = forge.calls.borrow().clone();
    assert!(did.contains(&"retarget:8:main".to_owned()), "{did:?}");
    // The only merge is the stack's own bottom pull request.
    assert_eq!(
        did.iter().filter(|c| c.starts_with("merge")).collect::<Vec<_>>(),
        ["merge:1:squash"]
    );
    assert!(!did.iter().any(|c| c.starts_with("retarget:9")), "{did:?}");
    // The repository is asked for the stack's own steps and no other:
    // no branch but the stack's own is pushed.
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        [
            "fetch:origin",
            "rebase:b1",
            "push:profile:origin",
            "delete:auth",
            "push:auth:origin",
            "abandon:ca2,ca1"
        ]
    );
    let told = outcome
        .steps
        .iter()
        .find(|step| matches!(step.action, LandAction::RetargetOther { .. }))
        .and_then(|step| step.detail.clone())
        .unwrap();
    assert_eq!(
        told,
        "Pointed #8 by @sam at main. It shows the landed commits its branch still carries as \
         its own until its author rebases \u{201c}their-mid\u{201d}"
    );

    // A merge commit lands the very commits their branch sits on:
    // nothing changes in what their pull request shows, and the plan
    // says that instead.
    let by_merge = LandOptions { method: Some(MergeMethod::Merge), ..opts() };
    let mut forge = StubLandForge::default();
    their_states(&mut forge);
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &by_merge).unwrap();
    assert!(matches!(
        plan.actions[0],
        LandAction::MergePr { method: MergeMethod::Merge, .. }
    ));
    assert!(
        plan.warnings.iter().any(|w| w.contains(
            "#8 by @sam is pointed at main before \u{201c}auth\u{201d} is deleted, and goes on \
             showing what it shows now: \u{201c}auth\u{201d} lands with its own commits."
        )),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn a_stack_on_their_branch_cannot_land_or_ship_even_with_bypass() {
    let mut snap = land_snapshot();
    crate::test_support::on_their_branch(&mut snap);
    let prs = pr_state(vec![open_pr(1, "auth", "kim/doc")], false);
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    let plan = plan_land(
        &snap,
        &prs,
        &forge_repo(),
        "auth",
        &forge,
        &at_plan(),
        &LandOptions {
            bypass: true,
            ..opts()
        },
    )
    .unwrap();
    assert!(plan
        .blockers
        .iter()
        .any(|b| !b.wait && b.message.contains("kim/doc@origin")));
    let ship = crate::plan_ship(&snap, None, "origin", "a2").unwrap();
    assert!(ship.blockers.iter().any(|b| b.contains("kim/doc@origin")));
}

/// A fetch that brings someone else's branch makes every change of
/// the stack under it immutable to jj. Those changes are held, not
/// landed: the plan and the run are the ones the same stack gets
/// without that branch. (Seen on the sandbox before this: Land
/// answered that the bookmark "points at immutable history —
/// everything under it is already part of trunk".)
#[test]
fn a_stack_someone_elses_branch_holds_lands_like_any_other() {
    // Their branch sits on the stack's top: every change of the
    // stack is under it.
    let held = |mut snap: RepoSnapshot| {
        for node in snap.nodes.iter_mut().filter(|n| ["a1", "a2", "b1"].contains(&n.id.as_str())) {
            node.kind = NodeKind::Immutable;
            node.held = true;
        }
        snap
    };
    let forge = || {
        let mut forge = StubLandForge::default();
        forge.states.insert(1, ready_state());
        forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
        forge
    };
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let plain = ready_plan(&forge());
    let plan = plan_land(
        &held(land_snapshot()),
        &prs,
        &forge_repo(),
        "profile",
        &forge(),
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.segments.iter().map(|s| s.bookmark.as_str()).collect::<Vec<_>>(),
        ["auth", "profile"]
    );
    assert_eq!(plan.actions, plain.actions);

    // And the run: the same steps reach the repository, the sweep of
    // the landed changes among them.
    let run = |after: RepoSnapshot| {
        let vcs = StubVcs::new(after);
        let outcome = execute_land(&plan, &vcs, &forge()).unwrap();
        assert!(!outcome.failed, "{:?}", outcome.steps);
        let calls = vcs.calls.borrow().clone();
        calls
    };
    let here = run(held(post_fetch_snapshot()));
    assert_eq!(here, run(post_fetch_snapshot()));
    assert!(here.iter().any(|c| c.starts_with("abandon")), "{here:?}");
    assert!(here.iter().any(|c| c.starts_with("rebase")), "{here:?}");
}

/// GitHub closes every open pull request based on a branch when the
/// branch is deleted (seen on the sandbox, merged or not). So the
/// cleanup asks GitHub by base at the moment it would delete, and
/// leaves the branch, here and on the remote, while one is based on
/// it: one opened since the plan was made, or one whose retarget did
/// not go through.
#[test]
fn a_landed_branch_is_not_deleted_under_a_pull_request_still_based_on_it() {
    // Opened after the plan was made: the plan knows nothing of #8.
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    *forge.open_by_base.borrow_mut() =
        vec![their_pr(8, "their-mid", "auth", "sam", "c0ffee08")];
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let detail = |wanted: fn(&LandAction) -> bool| {
        outcome
            .steps
            .iter()
            .find(|step| wanted(&step.action))
            .and_then(|step| step.detail.clone())
            .unwrap()
    };
    assert_eq!(
        detail(|a| matches!(a, LandAction::CleanupBookmark { .. })),
        "\u{201c}auth\u{201d} was left in place, here and on origin: #8 by @sam is still \
         based on it, and GitHub closes a pull request when its base branch is deleted. \
         Point it at another branch, and land again to clean up"
    );
    // Its changes stay with it: abandoning them would delete the
    // bookmark here, and the next push of deletions the branch.
    assert_eq!(
        detail(|a| matches!(a, LandAction::AbandonLanded { .. })),
        "\u{201c}auth\u{201d} was left in place, and its changes with it"
    );
    let here = vcs.calls.borrow().clone();
    assert!(!here.iter().any(|c| c.starts_with("delete") || c.starts_with("abandon")), "{here:?}");

    // The user's own next pull request, in a GitHub stack, which
    // GitHub left on the landed branch: after a push put the commits
    // on trunk it does not move a stack's bases, and lets no one
    // else. (On the sandbox the build before this deleted the branch
    // and GitHub closed the pull request.) The branch stays, and the
    // step says the way out.
    *forge.open_by_base.borrow_mut() = vec![PrSummary {
        author: Some("me".into()),
        ..open_pr(7, "profile", "auth")
    }];
    forge.states.get_mut(&7).unwrap().stack = Some(crate::pr::StackSeat {
        number: 90,
        position: 2,
        size: 2,
        base: "main".into(),
    });
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    let cleanup = outcome
        .steps
        .iter()
        .find(|step| matches!(step.action, LandAction::CleanupBookmark { .. }))
        .and_then(|step| step.detail.clone())
        .unwrap();
    assert_eq!(
        cleanup,
        "\u{201c}auth\u{201d} was left in place, here and on origin: #7 is still based on it, \
         and GitHub closes a pull request when its base branch is deleted. In a GitHub stack \
         only GitHub changes a base: land again in a moment, and if it is still based on \
         \u{201c}auth\u{201d} then, dissolve the stack (publish --no-stack) so that it can be \
         pointed elsewhere"
    );
    let here = vcs.calls.borrow().clone();
    assert!(!here.iter().any(|c| c.starts_with("delete") || c.starts_with("abandon")), "{here:?}");

    // Known to the plan, and GitHub refuses the retarget. The run
    // goes on, the branch stays, and the step says why.
    let prs = with_others();
    let mut forge = StubLandForge::default();
    their_states(&mut forge);
    forge.retarget_refused = vec![8];
    let plan =
        plan_land(&land_snapshot(), &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let retarget = outcome
        .steps
        .iter()
        .find(|step| matches!(step.action, LandAction::RetargetOther { .. }))
        .and_then(|step| step.detail.clone())
        .unwrap();
    assert!(
        retarget.starts_with("#8 by @sam could not be pointed at main")
            && retarget.ends_with("\u{201c}auth\u{201d} stays in place for it"),
        "{retarget}"
    );
    let here = vcs.calls.borrow().clone();
    assert!(here.contains(&"push:profile:origin".to_owned()), "{here:?}");
    assert!(!here.iter().any(|c| c.starts_with("delete") || c.starts_with("abandon")), "{here:?}");

    // Asking GitHub failed: nothing is deleted on a guess.
    struct Unreachable(StubLandForge);
    impl LandForge for Unreachable {
        fn find_merged_pr(&self, branch: &str) -> Result<Option<PrSummary>, ForgeError> {
            self.0.find_merged_pr(branch)
        }
        fn pr_land_state(&self, number: u64, base: &str) -> Result<PrLandState, ForgeError> {
            self.0.pr_land_state(number, base)
        }
        fn merge_pr(
            &self,
            number: u64,
            method: MergeMethod,
            expected_head: &str,
            commit_title: Option<&str>,
            commit_message: Option<&str>,
        ) -> Result<(), ForgeError> {
            self.0.merge_pr(number, method, expected_head, commit_title, commit_message)
        }
        fn enable_auto_merge(
            &self,
            node_id: &str,
            method: MergeMethod,
            expected_head: &str,
            commit_title: Option<&str>,
            commit_message: Option<&str>,
        ) -> Result<(), ForgeError> {
            self.0.enable_auto_merge(node_id, method, expected_head, commit_title, commit_message)
        }
        fn enqueue_pr(&self, node_id: &str, expected_head: &str) -> Result<(), ForgeError> {
            self.0.enqueue_pr(node_id, expected_head)
        }
        fn update_pr_base(&self, number: u64, base: &str) -> Result<(), ForgeError> {
            self.0.update_pr_base(number, base)
        }
        fn open_prs_based_on(&self, _base: &str) -> Result<Vec<PrSummary>, ForgeError> {
            Err(ForgeError::Network("GitHub is unreachable".into()))
        }
        fn mark_ready(&self, node_id: &str) -> Result<(), ForgeError> {
            self.0.mark_ready(node_id)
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
            self.0.merge_stacked(number, method, expected_head, commit_title, commit_message, bypass)
        }
        fn enqueue_stacked(
            &self,
            number: u64,
            expected_head: &str,
        ) -> Result<AsyncMerge, ForgeError> {
            self.0.enqueue_stacked(number, expected_head)
        }
        fn await_restack(&self, number: u64, from_head: &str) -> Result<Restack, ForgeError> {
            self.0.await_restack(number, from_head)
        }
    }
    let mut inner = StubLandForge::default();
    inner.states.insert(1, ready_state());
    inner.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&inner);
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &Unreachable(inner)).unwrap();
    assert!(outcome.failed);
    let failed = outcome.steps.iter().find(|s| s.status == SubmitStepStatus::Failed).unwrap();
    assert!(matches!(failed.action, LandAction::CleanupBookmark { .. }));
    assert!(
        failed.detail.as_deref().unwrap().contains("nothing was deleted, here or on origin"),
        "{:?}",
        failed.detail
    );
    assert!(!vcs.calls.borrow().iter().any(|c| c.starts_with("delete")));
}

/// The retarget of their pull request looks at it first, and leaves
/// what its author or GitHub did in the meantime: a pull request that
/// was closed, one that was pointed somewhere else since the plan was
/// made (found in review: it was pointed at trunk over the author's
/// choice), one GitHub already moved, and one in a GitHub stack.
#[test]
fn a_pull_request_its_author_moved_or_closed_is_left_as_it_is() {
    let told_by = |method: Option<MergeMethod>,
                   edit: &dyn Fn(&mut PrLandState),
                   post: RepoSnapshot|
     -> (String, Vec<String>) {
        let mut forge = StubLandForge::default();
        their_states(&mut forge);
        edit(forge.states.get_mut(&8).unwrap());
        forge.calls.borrow_mut().clear();
        let vcs = StubVcs::new(post);
        let answer = execute::retarget_other(
            8,
            "#8 by @sam",
            "their-mid",
            "auth",
            "main",
            "main",
            method,
            &forge,
            &vcs,
        )
        .unwrap();
        let asked: Vec<String> = forge
            .calls
            .borrow()
            .iter()
            .filter(|c| c.starts_with("retarget"))
            .cloned()
            .collect();
        (answer, asked)
    };
    // A run that only reconciles does not say how the branch landed.
    let told = |edit: &dyn Fn(&mut PrLandState), post: RepoSnapshot| told_by(None, edit, post);
    let untouched: Vec<String> = Vec::new();

    // Pointed at another branch by its author since the plan.
    let (answer, retargets) =
        told(&|land| land.base_branch = "release".into(), post_fetch_snapshot());
    assert_eq!(
        answer,
        "#8 by @sam targets \u{201c}release\u{201d} now, not \u{201c}auth\u{201d}: its base was \
         changed since this plan was made, and was left as it is"
    );
    assert_eq!(retargets, untouched);

    // Closed.
    let (answer, retargets) = told(&|land| land.state = PrState::Closed, post_fetch_snapshot());
    assert_eq!(answer, "#8 by @sam is no longer open; its base was left alone");
    assert_eq!(retargets, untouched);

    // On trunk already (GitHub moves it itself where the repository
    // deletes head branches on merge).
    let (answer, retargets) = told(&|land| land.base_branch = "main".into(), post_fetch_snapshot());
    assert!(answer.starts_with("GitHub already pointed #8 by @sam at main. It shows "), "{answer}");
    assert_eq!(retargets, untouched);

    // In a GitHub stack by now: only GitHub changes a base there.
    let (answer, retargets) = told(
        &|land| {
            land.stack = Some(crate::pr::StackSeat {
                number: 90,
                position: 3,
                size: 3,
                base: "main".into(),
            })
        },
        post_fetch_snapshot(),
    );
    assert_eq!(answer, "#8 by @sam is in a GitHub stack; GitHub moves its base itself");
    assert_eq!(retargets, untouched);

    // As the plan saw it: pointed at trunk, and told what it shows.
    // After a squash the landed commits are not trunk's own.
    let (answer, retargets) = told(&|_| {}, post_fetch_snapshot());
    assert_eq!(
        answer,
        "Pointed #8 by @sam at main. It shows the landed commits its branch still carries as \
         its own until its author rebases \u{201c}their-mid\u{201d}"
    );
    assert_eq!(retargets, ["retarget:8:main"]);
    // After a merge commit they are, and nothing changes for it: it
    // shows what it showed before. (Not "only its own changes": an
    // earlier round's rebase, or a published rewrite, may have
    // replaced commits under it, and those it goes on showing.)
    let as_it_was = "Pointed #8 by @sam at main. It shows what it showed before: \
                     \u{201c}auth\u{201d} landed with its own commits";
    let (answer, _) = told(&|_| {}, merge_landed_snapshot());
    assert_eq!(answer, as_it_was);
    // The plan's method decides where the plan says: the repository
    // is not asked (the fetch may have taken the bookmark with it,
    // where GitHub deletes head branches on merge).
    let (answer, _) = told_by(Some(MergeMethod::Merge), &|_| {}, post_fetch_snapshot());
    assert_eq!(answer, as_it_was);
    let (answer, _) = told_by(Some(MergeMethod::Squash), &|_| {}, merge_landed_snapshot());
    assert!(answer.ends_with("until its author rebases \u{201c}their-mid\u{201d}"), "{answer}");
}

/// GitHub lets no one else change a base inside one of its stacks.
/// In the stack this landing is part of it moves what is left itself.
/// A stack of someone else's that starts on a branch this run lands
/// would be left on a branch that cannot be deleted, and the plan
/// stops before anything merges. (Found in review: such a stack was
/// called "the same GitHub stack" and skipped.) A pull request from
/// a fork is pointed at trunk like any other.
#[test]
fn a_github_stack_of_someone_elses_on_a_branch_that_lands_stops_the_plan() {
    let snap = land_snapshot();
    let seat = |number: u64, position: u32, size: u32, base: &str| {
        Some(crate::pr::StackSeat { number, position, size, base: base.into() })
    };
    let mut forge = StubLandForge::default();
    their_states(&mut forge);
    let plan_with = |theirs: Vec<PrSummary>| {
        let mut all = vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")];
        all.extend(theirs);
        plan_land(
            &snap,
            &pr_state(all, false),
            &forge_repo(),
            "profile",
            &forge,
            &at_plan(),
            &opts(),
        )
        .unwrap()
    };
    let theirs = |plan: &LandPlan| -> Vec<u64> {
        plan.actions
            .iter()
            .filter_map(|action| match action {
                LandAction::RetargetOther { number, .. } => Some(*number),
                _ => None,
            })
            .collect()
    };

    // A stack of their own, rooted on the branch that lands.
    let plan = plan_with(vec![
        PrSummary { stack: seat(91, 1, 2, "auth"), ..their_pr(8, "their-mid", "auth", "sam", "c0ffee08") },
        PrSummary { stack: seat(91, 2, 2, "auth"), ..their_pr(10, "their-next", "their-mid", "kim", "c0ffee10") },
    ]);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    assert_eq!(
        plan.blockers[0].message,
        "#8 by @sam and #10 by @kim are in GitHub stack 91, a stack of their own that starts \
         on \u{201c}auth\u{201d}. GitHub lets no one else change a base inside a stack, so \
         they cannot be pointed at \u{201c}main\u{201d}, and \u{201c}auth\u{201d} could not be \
         deleted after landing without GitHub closing a pull request \u{2014} ask their \
         authors to move that stack off \u{201c}auth\u{201d}, or to dissolve it, and land then"
    );
    assert!(!plan.blockers[0].wait);
    assert!(theirs(&plan).is_empty());

    // Their stack starts on a branch that stays: nothing stops.
    let plan = plan_with(vec![PrSummary {
        stack: seat(92, 1, 2, "profile"),
        ..their_pr(9, "their-top", "profile", "kim", "c0ffee09")
    }]);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);

    // In the stack the landing is part of (its base is trunk): GitHub
    // moves it, and the plan says so.
    let plan = plan_with(vec![PrSummary {
        stack: seat(90, 3, 3, "main"),
        ..their_pr(9, "their-top", "profile", "kim", "c0ffee09")
    }]);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(theirs(&plan).is_empty());
    assert!(
        plan.warnings.iter().any(|w| w.starts_with(
            "#9 by @kim is in the same GitHub stack and is someone else's: Land never merges it"
        )),
        "{:?}",
        plan.warnings
    );

    // From a fork: its base is this repository's branch all the same.
    let plan = plan_with(vec![PrSummary {
        head_owner: Some("a-fork".into()),
        ..their_pr(8, "auth", "auth", "sam", "c0ffee08")
    }]);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(theirs(&plan), [8]);
}

/// Their pull request was added to our GitHub stack, on top, and the
/// whole stack lands in one request. Its base branch lands and is
/// deleted, and it still gets no step: in a stack only GitHub changes
/// a base, and it moves what is left above a merge itself. The plan
/// says so.
#[test]
fn someone_elses_pull_request_in_our_github_stack_gets_no_step() {
    let snap = stacked_snapshot();
    let forge = stacked_forge();
    let mut all = stacked_prs().report.prs;
    all.push(PrSummary {
        stack: seat(3, 3),
        ..their_pr(9, "their-top", "profile", "kim", "c0ffee09")
    });
    let plan =
        plan_land(&snap, &pr_state(all, false), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        matches!(&plan.actions[0], LandAction::MergePr { number: 7, with, .. } if with.len() == 1),
        "{:?}",
        plan.actions
    );
    assert!(
        !plan.actions.iter().any(|a| matches!(a, LandAction::RetargetOther { .. })),
        "{:?}",
        plan.actions
    );
    assert!(
        plan.warnings.iter().any(|w| w.starts_with(
            "#9 by @kim is in the same GitHub stack and is someone else's: Land never merges it"
        )),
        "{:?}",
        plan.warnings
    );
}

/// The sweep finds someone else's branch still sitting on the landed
/// commits (nothing here moves their branch): they stay, and that is
/// told as what happened, not as a failure.
#[test]
fn landed_changes_someone_elses_branch_still_sits_on_are_left_without_failing() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    let mut vcs = StubVcs::new(post_fetch_snapshot());
    vcs.abandon_leaves =
        Some("Left ca2, ca1 in place: their-mid@origin still builds on them".into());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let sweep = outcome
        .steps
        .iter()
        .find(|step| matches!(step.action, LandAction::AbandonLanded { .. }))
        .unwrap();
    assert_eq!(sweep.status, SubmitStepStatus::Done);
    assert_eq!(
        sweep.detail.as_deref(),
        Some("Left ca2, ca1 in place: their-mid@origin still builds on them")
    );

    // With the landed bookmark deleted, commits their branch holds
    // are no longer drawn as the stack's: there is nothing to sweep.
    // That is not "part of trunk's history", which is what the step
    // says of a merge-commit landing.
    let sweep_of = |resting: &[&str]| {
        let mut after = post_fetch_snapshot();
        after.nodes.retain(|n| n.id != "a1" && n.id != "a2");
        after.nodes[0].parents = vec!["s".into()];
        // (The fixture gives `b1` a commit id that starts like a2's,
        // for the hand-off that ends the run. Here it must not read
        // as one of the landed commits, and the hand-off, which then
        // finds another head than GitHub's, is not what is looked at.)
        after.nodes[0].commit_id = "cb1rebased".into();
        let mut vcs = StubVcs::new(after).knowing("a2", "ca2");
        vcs.resting = resting.iter().map(|name| (*name).to_owned()).collect();
        let outcome = execute_land(&plan, &vcs, &forge).unwrap();
        outcome
            .steps
            .iter()
            .find(|step| matches!(step.action, LandAction::AbandonLanded { .. }))
            .and_then(|step| step.detail.clone())
            .unwrap()
    };
    assert_eq!(
        sweep_of(&["their-mid@origin"]),
        "\u{201c}auth\u{201d}'s landed changes stay in place: their-mid@origin still builds \
         on them"
    );
    assert_eq!(
        sweep_of(&[]),
        "\u{201c}auth\u{201d}'s landed changes need no sweeping: they are part of trunk's \
         history, or gone from here already"
    );
}

#[test]
fn merged_bottom_plans_reconcile_only() {
    let snap = land_snapshot();
    // auth has no open PR — it merged on GitHub.
    let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions,
        vec![
            LandAction::FetchRemote { remote: "origin".into() },
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca1".into(),
                top_commit: "ca2".into(),
            },
            LandAction::RetargetPr {
                number: 7,
                bookmark: "profile".into(),
                to_base: "main".into(),
            },
            LandAction::RebaseOntoTrunk {
                root_change: "b1".into(),
                moves: 1,
                off: vec!["ca2".into()],
            },
            LandAction::PushStack { bookmarks: vec!["profile".into()] },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
        ]
    );
    assert_eq!(
        plan.segments[0].status,
        LandSegmentStatus::Merged { number: 1, url: "https://github.com/o/r/pull/1".into() }
    );
    // The PR above stays put this run — merging it now would land the
    // stale pre-rebase diff. Its land state was asked once for the
    // auto-merge hand-off (the stub has none, so no chain planned).
    assert_eq!(plan.segments[1].status, LandSegmentStatus::Stacked);
    assert_eq!(
        forge.calls.borrow().as_slice(),
        ["find_merged:auth", "land_state:7"]
    );
}

#[test]
fn automation_rechecks_the_same_blockers_before_each_handoff() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    for queue in [false, true] {
        let mut forge = StubLandForge::default();
        let pending = PrLandState {
            queue_on_base: queue,
            queue_method: queue.then_some(MergeMethod::Squash),
            checks: ChecksRollup::Pending,
            ..ready_state()
        };
        forge.states.insert(1, pending.clone());
        let plan = plan_land(
            &snap,
            &prs,
            &forge_repo(),
            "profile",
            &forge,
            &at_plan(),
            &opts(),
        )
        .unwrap();
        assert_eq!(plan.actions.len(), 1);
        let changes: [fn(&mut PrLandState); 5] = [
            |pr| pr.state = PrState::Closed,
            |pr| pr.mergeable = Mergeable::Conflicting,
            |pr| pr.review = ReviewDecision::ChangesRequested,
            |pr| pr.checks = ChecksRollup::Failing,
            |pr| pr.is_draft = true,
        ];
        for change in changes {
            let mut blocked = pending.clone();
            change(&mut blocked);
            forge.states.insert(1, blocked);
            let outcome = execute_land(&plan, &StubVcs::new(land_snapshot()), &forge).unwrap();
            assert!(outcome.failed, "{:?}", outcome.steps);
        }
        assert!(!forge
            .calls
            .borrow()
            .iter()
            .any(|c| c.starts_with("auto_merge:") || c.starts_with("enqueue:")));
    }
}

#[test]
fn a_review_on_the_next_pr_stops_the_handoff_but_allows_cleanup() {
    for merged in [false, true] {
        let mut prs = vec![open_pr(7, "profile", "auth")];
        let mut forge = StubLandForge::default();
        if merged {
            forge.merged.insert("auth".into(), merged_pr(1, "auth"));
        } else {
            prs.push(open_pr(1, "auth", "main"));
            forge.states.insert(1, ready_state());
        }
        forge.states.insert(
            7,
            PrLandState {
                base_branch: "auth".into(),
                review: ReviewDecision::ChangesRequested,
                ..ready_state()
            },
        );
        let plan = plan_land(
            &land_snapshot(),
            &pr_state(prs, false),
            &forge_repo(),
            "profile",
            &forge,
            &at_plan(),
            &opts(),
        )
        .unwrap();
        assert!(plan.blockers.is_empty() && !plan.actions.is_empty());
        assert!(!plan
            .actions
            .iter()
            .any(|a| matches!(a, LandAction::EnableAutoMerge { .. })));
    }
}

#[test]
fn reconcile_only_run_chains_auto_merge_on_the_next_pr() {
    let snap = land_snapshot();
    let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions.last(),
        Some(&LandAction::EnableAutoMerge {
            number: 7,
            bookmark: "profile".into(),
            method: MergeMethod::Squash,
            expected_head: None,
            commit_title: Some("PR 7 (#7)".into()),
            commit_message: Some("profile: avatars".into()),
        }),
        "{:?}",
        plan.actions
    );
    assert!(
        plan.warnings.iter().any(|w| w.contains("auto-merges once")),
        "{:?}",
        plan.warnings
    );

    // A repo without auto-merge skips the hand-off quietly.
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(
        7,
        PrLandState {
            base_branch: "auth".into(),
            auto_merge_allowed: false,
            ..ready_state()
        },
    );
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(
        !plan
            .actions
            .iter()
            .any(|a| matches!(a, LandAction::EnableAutoMerge { .. })),
        "{:?}",
        plan.actions
    );
}

#[test]
fn whole_stack_merged_plans_cleanup_only() {
    let snap = land_snapshot();
    let prs = pr_state(vec![], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.merged.insert("profile".into(), merged_pr(7, "profile"));

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions,
        vec![
            LandAction::FetchRemote { remote: "origin".into() },
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca1".into(),
                top_commit: "ca2".into(),
            },
            LandAction::CheckLanded {
                number: 7,
                bookmark: "profile".into(),
                bottom_commit: "cb1".into(),
                top_commit: "cb1".into(),
            },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::CleanupBookmark {
                bookmark: "profile".into(),
                commit: "cb1".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "profile".into(),
                change_ids: vec!["b1".into()],
                commits: vec!["cb1".into()],
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
        ]
    );
    // The working copy sits on the landed head; the plan says so.
    assert!(
        plan.warnings.iter().any(|w| w.contains("working copy")),
        "{:?}",
        plan.warnings
    );
}

#[test]
fn missing_pr_above_merged_bottom_reconciles_with_a_warning() {
    let mut snap = land_snapshot();
    // profile never got a PR.
    snap.bookmarks[2].sync = SyncState::LocalOnly;
    snap.bookmarks[2].remote = None;
    let prs = pr_state(vec![], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    // Reconcile still runs; no push (profile was never pushed), no
    // retarget (no PR above).
    assert_eq!(
        plan.actions,
        vec![
            LandAction::FetchRemote { remote: "origin".into() },
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca1".into(),
                top_commit: "ca2".into(),
            },
            LandAction::RebaseOntoTrunk {
                root_change: "b1".into(),
                moves: 1,
                off: vec!["ca2".into()],
            },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
        ]
    );
    assert!(
        plan.warnings.iter().any(|w| w.contains("no pull request yet")),
        "{:?}",
        plan.warnings
    );
    assert_eq!(plan.segments[1].status, LandSegmentStatus::Stacked);
}

#[test]
fn no_pr_at_the_bottom_blocks() {
    let snap = land_snapshot();
    let prs = pr_state(vec![], false);
    let forge = StubLandForge::default();

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty());
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.message.contains("has no pull request") && !b.wait),
        "{:?}",
        plan.blockers
    );
    assert_eq!(plan.segments[0].status, LandSegmentStatus::Waiting);
}

#[test]
fn pending_checks_prefer_auto_merge_when_the_repo_allows() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            checks: ChecksRollup::Pending,
            ..ready_state()
        },
    );

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions,
        vec![LandAction::EnableAutoMerge {
            number: 1,
            bookmark: "auth".into(),
            method: MergeMethod::Squash,
            expected_head: Some("ca2feedface".into()),
            commit_title: Some("PR 1 (#1)".into()),
            commit_message: Some("auth: login flow\n\nauth: sessions".into()),
        }]
    );
    assert!(
        plan.warnings.iter().any(|w| w.contains("auto-merge")),
        "{:?}",
        plan.warnings
    );

    // With auto-merge disabled on the repo, the same state blocks.
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            checks: ChecksRollup::Pending,
            auto_merge_allowed: false,
            ..ready_state()
        },
    );
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty());
    // A pending-checks wait is transient — an auto-land job may watch
    // through it even though the manual flow is blocked.
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.message.contains("checks are still running") && b.wait),
        "{:?}",
        plan.blockers
    );
    // It says what Jiji does, which is true for a job too.
    assert_eq!(
        plan.blockers[0].message,
        "#1's checks are still running \u{2014} this repository has auto-merge disabled, \
         so Jiji merges it itself when it settles"
    );
}

#[test]
fn queue_protected_trunk_enqueues() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            queue_on_base: true,
            queue_method: Some(MergeMethod::Squash),
            ..ready_state()
        },
    );

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert_eq!(
        plan.actions,
        vec![LandAction::EnqueuePr {
            number: 1,
            bookmark: "auth".into(),
            method: MergeMethod::Squash,
            expected_head: "ca2feedface".into(),
        }]
    );
    assert!(
        plan.warnings.iter().any(|w| w.contains("merge queue")),
        "{:?}",
        plan.warnings
    );

    let outcome = execute_land(&plan, &StubVcs::new(land_snapshot()), &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(
        forge.enqueue_calls.borrow().as_slice(),
        [("NODE1".into(), "ca2feedface".into())]
    );

    // enqueuePullRequest cannot override the queue's method. An
    // explicit mismatch must be visible as a blocker, never silently
    // accepted as the queue's configured method.
    let requested = LandOptions {
        method: Some(MergeMethod::Rebase),
        bypass: false,
    };
    let mismatch = plan_land(
        &snap,
        &prs,
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &requested,
    )
    .unwrap();
    assert!(mismatch.actions.is_empty(), "{:?}", mismatch.actions);
    assert!(
        mismatch
            .blockers
            .iter()
            .any(|b| b.message.contains("merge queue uses squash")
                && b.message.contains("requested rebase")),
        "{:?}",
        mismatch.blockers
    );
}

#[test]
fn blocked_states_plan_nothing_and_say_why() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    // The `wait` flag separates conditions GitHub may clear by itself
    // from states that require a local rebase or another user action.
    for (state, needle, wait) in [
        (
            PrLandState { mergeable: Mergeable::Conflicting, ..ready_state() },
            "merge conflicts",
            false,
        ),
        (
            PrLandState { mergeable: Mergeable::Unknown, ..ready_state() },
            "still working out",
            true,
        ),
        (
            PrLandState { review: ReviewDecision::ChangesRequested, ..ready_state() },
            "changes were requested",
            false,
        ),
        (
            PrLandState { checks: ChecksRollup::Failing, ..ready_state() },
            "checks are failing",
            false,
        ),
        (
            PrLandState { base_branch: "old-base".into(), ..ready_state() },
            "still targets",
            false,
        ),
        (
            PrLandState {
                merge_state: MergeStateStatus::Behind,
                ..ready_state()
            },
            "is behind",
            false,
        ),
        (
            PrLandState {
                merge_state: MergeStateStatus::Blocked,
                auto_merge_allowed: false,
                ..ready_state()
            },
            "blocked by a repository requirement",
            true,
        ),
    ] {
        let mut forge = StubLandForge::default();
        forge.states.insert(1, state);
        let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
        assert!(plan.actions.is_empty(), "{needle}: {:?}", plan.actions);
        assert!(
            plan.blockers
                .iter()
                .any(|b| b.message.contains(needle) && b.wait == wait),
            "{needle}: {:?}",
            plan.blockers
        );
        assert_eq!(plan.segments[0].status, LandSegmentStatus::Waiting);
    }
}

#[test]
fn draft_candidate_is_promoted_then_merged() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, PrLandState { is_draft: true, ..ready_state() });

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions[0],
        LandAction::MarkReadyPr {
            number: 1,
            bookmark: "auth".into(),
        }
    );
    assert!(
        matches!(plan.actions[1], LandAction::MergePr { number: 1, .. }),
        "{:?}",
        plan.actions
    );

    // A draft waiting on checks promotes, then hands to auto-merge.
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            is_draft: true,
            checks: ChecksRollup::Pending,
            ..ready_state()
        },
    );
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert_eq!(
        plan.actions,
        vec![
            LandAction::MarkReadyPr {
                number: 1,
                bookmark: "auth".into(),
            },
            LandAction::EnableAutoMerge {
                number: 1,
                bookmark: "auth".into(),
                method: MergeMethod::Squash,
                expected_head: Some("ca2feedface".into()),
                commit_title: Some("PR 1 (#1)".into()),
                commit_message: Some("auth: login flow\n\nauth: sessions".into()),
            },
        ]
    );
}

#[test]
fn requested_method_is_honored_or_blocked() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());

    let rebase = LandOptions {
        method: Some(MergeMethod::Rebase),
        bypass: false,
    };
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &rebase).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        matches!(
            plan.actions[0],
            LandAction::MergePr { method: MergeMethod::Rebase, .. }
        ),
        "{:?}",
        plan.actions
    );
    assert_eq!(plan.options, rebase);

    // A method the repo forbids blocks with its name, not a fallback.
    let mut forge = StubLandForge::default();
    forge
        .states
        .insert(1, PrLandState { allows_rebase: false, ..ready_state() });
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &rebase).unwrap();
    assert!(plan.actions.is_empty());
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.message.contains("does not allow rebase merges") && !b.wait),
        "{:?}",
        plan.blockers
    );
}

#[test]
fn bypass_merges_through_waits_and_soft_blockers() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            checks: ChecksRollup::Failing,
            review: ReviewDecision::ChangesRequested,
            ..ready_state()
        },
    );

    let bypass = LandOptions {
        method: None,
        bypass: true,
    };
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &bypass).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        matches!(plan.actions[0], LandAction::MergePr { number: 1, .. }),
        "{:?}",
        plan.actions
    );
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("Bypassing") && w.contains("requested changes")),
        "{:?}",
        plan.warnings
    );
    // No auto-merge hand-off in a bypass run — the next run bypasses
    // right through as well.
    assert!(
        !plan
            .actions
            .iter()
            .any(|a| matches!(a, LandAction::EnableAutoMerge { .. })),
        "{:?}",
        plan.actions
    );

    // Bypass also merges straight past a queue-protected trunk.
    let mut forge = StubLandForge::default();
    forge
        .states
        .insert(1, PrLandState { queue_on_base: true, ..ready_state() });
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &bypass).unwrap();
    assert!(
        matches!(plan.actions[0], LandAction::MergePr { .. }),
        "{:?}",
        plan.actions
    );

    // The same explicit bypass still means a direct attempt when a
    // previous run already armed GitHub automation.
    for state in [
        PrLandState {
            auto_merge_enabled: true,
            ..ready_state()
        },
        PrLandState {
            in_merge_queue: true,
            queue_on_base: true,
            queue_method: Some(MergeMethod::Squash),
            ..ready_state()
        },
    ] {
        let mut forge = StubLandForge::default();
        forge.states.insert(1, state);
        let plan =
            plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &bypass).unwrap();
        assert!(
            matches!(plan.actions[0], LandAction::MergePr { .. }),
            "{:?}",
            plan.actions
        );
    }

    // Hard impossibilities still block: conflicts are not a protection.
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState { mergeable: Mergeable::Conflicting, ..ready_state() },
    );
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &bypass).unwrap();
    assert!(plan.actions.is_empty());
    assert!(
        plan.blockers.iter().any(|b| b.message.contains("conflicts")),
        "{:?}",
        plan.blockers
    );
}

#[test]
fn unstable_merge_state_treats_failing_checks_as_optional() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            checks: ChecksRollup::Failing,
            merge_state: MergeStateStatus::Unstable,
            ..ready_state()
        },
    );

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        matches!(plan.actions[0], LandAction::MergePr { number: 1, .. }),
        "{:?}",
        plan.actions
    );
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("does not require")),
        "{:?}",
        plan.warnings
    );

    // A clean merge state also skips the pending-checks hand-off:
    // nothing required is outstanding, so the merge runs now.
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            checks: ChecksRollup::Pending,
            merge_state: MergeStateStatus::Clean,
            ..ready_state()
        },
    );
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(
        matches!(plan.actions[0], LandAction::MergePr { .. }),
        "{:?}",
        plan.actions
    );
}

#[test]
fn loose_work_off_a_mid_segment_landed_change_rebases_too() {
    // main(m) ── a1 ── a2 (auth) ── b1 (profile, @), plus loose work x
    // hanging off a1 — landing auth must move x onto the new trunk,
    // not leave the abandon to reparent it onto stale history.
    let snap = snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a2"], &["profile"]),
            node("x", "spike: retries", NodeKind::Mutable, &["a1"], &[]),
            node("a2", "auth: sessions", NodeKind::Mutable, &["a1"], &["auth"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Ahead, false),
        ],
    );
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    let rebased: Vec<&str> = plan
        .actions
        .iter()
        .filter_map(|a| match a {
            LandAction::RebaseOntoTrunk { root_change, .. } => Some(root_change.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(rebased, ["b1", "x"], "{:?}", plan.actions);
}

#[test]
fn out_of_sync_bookmark_blocks_the_merge() {
    let mut snap = land_snapshot();
    snap.bookmarks[1].sync = SyncState::Ahead;
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty());
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.message.contains("GitHub branch differ") && !b.wait),
        "{:?}",
        plan.blockers
    );
}

#[test]
fn automation_already_running_plans_nothing() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            auto_merge_enabled: true,
            ..ready_state()
        },
    );

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty());
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.warnings
            .iter()
            .any(|w| w.contains("auto-merge is already enabled")),
        "{:?}",
        plan.warnings
    );
    assert_eq!(plan.segments[0].status, LandSegmentStatus::Landing);
}

#[test]
fn merge_commit_landing_skips_the_abandon() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            allows_squash: false,
            allows_rebase: false,
            ..ready_state()
        },
    );

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(matches!(
        plan.actions[0],
        LandAction::MergePr { method: MergeMethod::Merge, .. }
    ));
    assert!(
        !plan
            .actions
            .iter()
            .any(|a| matches!(a, LandAction::AbandonLanded { .. })),
        "a merge-commit landing keeps the local changes as trunk ancestry: {:?}",
        plan.actions
    );
    assert!(plan
        .actions
        .iter()
        .any(|a| matches!(a, LandAction::CleanupBookmark { .. })));
}

/// The world after a squash merge landed and the fetch imported it:
/// trunk moved to the squash commit, the stack rebased locally is still
/// pending, auth's branch survived (no delete-on-merge).
fn post_fetch_snapshot() -> RepoSnapshot {
    let mut answer = snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a2"], &["profile"]),
            node("a2", "auth: sessions", NodeKind::Mutable, &["a1"], &["auth"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node("s", "auth (squash)", NodeKind::Immutable, &["m"], &["main"]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "s", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Ahead, false),
        ],
    );
    // Model the post-push Git head used by the chained auto-merge
    // lease. Real snapshots carry jj's unique short prefix.
    answer.nodes[0].commit_id = "ca2feedface".into();
    answer
}

// Snapshots list untracked branches before a local bookmark of the same name.
fn post_with_mirror() -> RepoSnapshot {
    let mut post = post_fetch_snapshot();
    for name in ["auth", "profile"] {
        let mut other = bookmark(name, "m", SyncState::RemoteOnly, false);
        other.is_local = false;
        other.remote = Some("mirror".into());
        post.bookmarks.insert(0, other);
    }
    post
}

fn ready_plan(forge: &StubLandForge) -> LandPlan {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    plan_land(&snap, &prs, &forge_repo(), "profile", forge, &at_plan(), &opts()).unwrap()
}

/// Seen on the sandbox, with the repository set to delete head
/// branches on merge: GitHub deletes the landed branch a moment after
/// the merge, later than the run's fetch, and the push of the
/// deletion is refused ("moved on the remote since the last fetch").
/// Every landing failed at this step, and the landed change was left
/// behind. A fetch settles it: with the branch gone, the step is
/// done, and the sweep after it runs.
#[test]
fn a_branch_github_deleted_after_the_fetch_is_not_a_failed_cleanup() {
    let forge = || {
        let mut forge = StubLandForge::default();
        forge.states.insert(1, ready_state());
        forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
        forge
    };
    let plan = ready_plan(&forge());
    let cleanup = |outcome: &LandOutcome| {
        outcome
            .steps
            .iter()
            .find(|step| matches!(step.action, LandAction::CleanupBookmark { .. }))
            .map(|step| (step.status, step.detail.clone().unwrap_or_default()))
            .unwrap()
    };

    let mut vcs = StubVcs::new(post_fetch_snapshot());
    vcs.refuses_deletion = vec!["auth".into()];
    vcs.gone_at_fetch = vec!["auth".into()];
    let outcome = execute_land(&plan, &vcs, &forge()).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(
        cleanup(&outcome),
        (
            SubmitStepStatus::Done,
            "Deleted \u{201c}auth\u{201d} here; GitHub had deleted its branch on origin already"
                .to_owned()
        )
    );
    // The landed changes are swept after it, as in any other run.
    let calls = vcs.calls.borrow().clone();
    let at = |what: &str| calls.iter().position(|c| c == what);
    assert!(at("push:auth:origin") < at("abandon:ca2,ca1"), "{calls:?}");
    assert!(at("abandon:ca2,ca1").is_some(), "{calls:?}");

    // The push is refused and the branch is still there after the
    // fetch: something else moved it. That is a failure, as before.
    let mut vcs = StubVcs::new(post_fetch_snapshot());
    vcs.refuses_deletion = vec!["auth".into()];
    let outcome = execute_land(&plan, &vcs, &forge()).unwrap();
    assert!(outcome.failed);
    let (status, detail) = cleanup(&outcome);
    assert_eq!(status, SubmitStepStatus::Failed);
    assert!(detail.contains("auth moved on the remote since the last fetch"), "{detail}");
    assert!(!vcs.calls.borrow().iter().any(|c| c.starts_with("abandon")));
}

#[test]
fn execute_runs_merge_and_reconcile_in_order() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_with_mirror());

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(outcome
        .steps
        .iter()
        .all(|s| s.status == SubmitStepStatus::Done));
    assert_eq!(
        forge.calls.borrow().as_slice(),
        [
            "land_state:1",
            "merge:1:squash",
            // The landing check asks which commit #1 merged as.
            "land_state:1",
            "land_state:7",
            "retarget:7:main",
            "land_state:7",
            "auto_merge:NODE1:squash",
        ]
    );
    // The repository was asked about exactly the planned changes.
    assert_eq!(vcs.asked.borrow().as_slice(), ["landed1:ca1..ca2"]);
    assert_eq!(
        forge.automation_calls.borrow().as_slice(),
        [(
            "NODE1".into(),
            MergeMethod::Squash,
            "ca2feedface".into(),
            Some("PR 7 (#7)".into()),
            Some("profile: avatars".into()),
        )]
    );
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        [
            "fetch:origin",
            "rebase:b1",
            "push:profile:origin",
            "delete:auth",
            "push:auth:origin",
            "abandon:ca2,ca1",
        ]
    );
}

/// Seen on GitHub: a flag trunk had turned on ended up off after a
/// stack landed one pull request at a time, where its tip in one go
/// would have left it on. Each merge passed its own check. The plan
/// now asks the repository whether the two ways end the same before
/// the first merge, and a difference stops it there.
#[test]
fn landing_that_would_not_end_as_the_tip_is_stopped_before_the_first_merge() {
    let snap = land_snapshot();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    let differing = || {
        let mut vcs = at_plan();
        vcs.tip = TipCheck::Differs { paths: vec!["flag.txt".into()], more: 0 };
        vcs
    };

    let vcs = differing();
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    let [blocker] = plan.blockers.as_slice() else {
        panic!("{:?}", plan.blockers);
    };
    assert!(!blocker.wait && !blocker.fetch, "a person has to look");
    assert!(
        blocker.message.contains("would not end where landing its tip in one go would")
            && blocker.message.contains("flag.txt")
            && blocker.message.contains("Rebase the stack onto \u{201c}main\u{201d} and publish"),
        "{}",
        blocker.message
    );
    // Asked about the pull request that lands first and the top of
    // the stack, on the branch the plan names.
    assert_eq!(vcs.tip_asked.borrow().as_slice(), ["ca1..ca2..cb1"]);
    assert!(vcs.trunks.borrow().iter().all(|t| t == "main"));

    // The same before the first pull request is handed to GitHub's
    // auto-merge.
    let mut waiting = StubLandForge::default();
    waiting.states.insert(
        1,
        PrLandState {
            checks: ChecksRollup::Pending,
            merge_state: MergeStateStatus::Blocked,
            ..ready_state()
        },
    );
    let vcs = differing();
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &waiting, &vcs, &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(plan.blockers.iter().any(|b| b.message.contains("its tip in one go")));

    // One pull request is its own tip: there is nothing to ask.
    let vcs = differing();
    let plan = plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &vcs, &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(vcs.tip_asked.borrow().is_empty());

    // GitHub's rebase method replays every commit, whichever pull
    // request is merged: nothing to compare.
    let vcs = differing();
    let rebase = LandOptions { method: Some(MergeMethod::Rebase), ..opts() };
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &vcs, &rebase).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(vcs.tip_asked.borrow().is_empty());
    assert!(matches!(
        plan.actions[0],
        LandAction::MergePr { number: 1, method: MergeMethod::Rebase, .. }
    ));

    // A shape the repository does not judge lands as it always did.
    let mut vcs = at_plan();
    vcs.tip = TipCheck::Unknown;
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(matches!(plan.actions[0], LandAction::MergePr { number: 1, .. }));
}

/// While #1 merges, someone replaces #7's branch on GitHub. The run's
/// fetch follows it: the bookmark and GitHub agree again, about a
/// commit this plan never saw. The change the plan listed is gone, so
/// its rebase has nothing to do and says so. Auto-merge is not armed
/// on what the fetch brought.
#[test]
fn auto_merge_is_not_armed_on_a_branch_the_fetch_replaced() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(
        7,
        PrLandState {
            base_branch: "auth".into(),
            head_commit: "cx9feedface".into(),
            ..ready_state()
        },
    );
    let plan = ready_plan(&forge);
    assert!(
        matches!(plan.actions.last(), Some(LandAction::EnableAutoMerge { number: 7, .. })),
        "{:?}",
        plan.actions
    );
    forge.calls.borrow_mut().clear();
    // After the fetch: "profile" on the replacement, in sync, and b1
    // nowhere.
    let replaced = snapshot(
        vec![
            node("x9", "something else", NodeKind::Mutable, &["s"], &["profile"]),
            node("a2", "auth: sessions", NodeKind::WorkingCopy, &["a1"], &["auth"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node("s", "auth (squash)", NodeKind::Immutable, &["m"], &["main"]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "s", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "x9", SyncState::Synced, false),
        ],
    );
    let vcs = StubVcs::new(replaced);

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed, "{:?}", outcome.steps);
    let failed = outcome
        .steps
        .iter()
        .find(|s| s.status == SubmitStepStatus::Failed)
        .expect("a step failed");
    assert!(matches!(failed.action, LandAction::EnableAutoMerge { number: 7, .. }));
    let story = failed.detail.as_deref().unwrap();
    assert!(
        story.contains("does not hold what this plan was made for any more")
            && story.contains("it has x9 now, and the plan listed b1")
            && story.contains("Auto-merge was not armed on #7"),
        "{story}"
    );
    assert!(forge.automation_calls.borrow().is_empty());
    // Everything before it ran: the landed pull request is cleaned up.
    assert!(vcs.calls.borrow().iter().any(|c| c == "abandon:ca2,ca1"));
}

/// Seen on GitHub: the lower pull request had merged, trunk had
/// turned a flag on by itself, and of the two pull requests left one
/// turned it on and the next off again. Resumed, Land rebased both
/// onto trunk, which made the first a no-op and the second undo
/// trunk's change; their tip in one go would have left it alone. The
/// plan's comparison is for a first merge and had nothing to ask. So
/// the rebase asks, and stops before it rewrites anything.
#[test]
fn the_rest_of_a_stack_is_not_rebased_when_that_would_not_end_as_its_tip() {
    // main(m) ── a1 (auth, #1 merged) ── b1 (profile, #7) ── c1 (cloud, #9, @).
    let three = |trunk: &str| {
        let mut nodes = vec![
            node("c1", "cloud: sync", NodeKind::WorkingCopy, &["b1"], &["cloud"]),
            node("b1", "profile: avatars", NodeKind::Mutable, &["a1"], &["profile"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &["auth"]),
        ];
        if trunk == "s" {
            nodes.push(node("s", "auth (squash)", NodeKind::Immutable, &["m"], &["main"]));
            nodes.push(node("m", "release", NodeKind::Immutable, &[], &[]));
        } else {
            nodes.push(node("m", "release", NodeKind::Immutable, &[], &["main"]));
        }
        snapshot(
            nodes,
            vec![
                bookmark("main", trunk, SyncState::Synced, true),
                bookmark("auth", "a1", SyncState::Synced, false),
                bookmark("profile", "b1", SyncState::Synced, false),
                bookmark("cloud", "c1", SyncState::Synced, false),
            ],
        )
    };
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(
        7,
        PrLandState {
            base_branch: "auth".into(),
            head_commit: "cb1feedface".into(),
            auto_merge_allowed: false,
            ..ready_state()
        },
    );
    let prs = pr_state(
        vec![
            PrSummary { head_commit: "cb1feedface".into(), ..open_pr(7, "profile", "auth") },
            PrSummary { head_commit: "cc1feedface".into(), ..open_pr(9, "cloud", "profile") },
        ],
        false,
    );
    let plan =
        plan_land(&three("m"), &prs, &forge_repo(), "cloud", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.actions.iter().any(
            |a| matches!(a, LandAction::RebaseOntoTrunk { root_change, .. } if root_change == "b1")
        ),
        "{:?}",
        plan.actions
    );

    let mut vcs = StubVcs::new(three("s"));
    vcs.tip = TipCheck::Differs { paths: vec!["flag.txt".into()], more: 0 };
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed, "{:?}", outcome.steps);
    let failed = outcome
        .steps
        .iter()
        .find(|s| s.status == SubmitStepStatus::Failed)
        .expect("a step failed");
    assert!(matches!(failed.action, LandAction::RebaseOntoTrunk { .. }), "{:?}", failed.action);
    let story = failed.detail.as_deref().unwrap();
    assert!(
        story.contains("would not end on \u{201c}main\u{201d} as its tip would in one go")
            && story.contains("flag.txt")
            // What it says was left alone is what the stop is about: a
            // chain off to the side may have been rebased before it.
            && story.contains("b1 and what is above it were not rebased, and nothing was pushed")
            && !story.contains("Nothing was rebased")
            && story.contains("rebase b1 onto \u{201c}main\u{201d} yourself"),
        "{story}"
    );
    // Every change of what is left in turn, from its bottom to the
    // stack's head, on the plan's trunk.
    assert_eq!(vcs.tip_asked.borrow().as_slice(), ["cb1..cb1..cc1"]);
    assert!(vcs.trunks.borrow().iter().all(|t| t == "main"));
    let calls = vcs.calls.borrow();
    assert!(
        !calls.iter().any(|c| c.starts_with("rebase") || c.starts_with("push")
            || c.starts_with("delete") || c.starts_with("abandon")),
        "{calls:?}"
    );
    drop(calls);

    // Where the two agree, the reconcile goes through as before.
    let vcs = StubVcs::new(three("s"));
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(vcs.calls.borrow().iter().any(|c| c == "rebase:b1"));

    // The comparison is made for a stack someone else's branch holds
    // as well: its changes are immutable to jj and are still what the
    // pull requests land.
    let mut held = three("s");
    for node in held.nodes.iter_mut().filter(|n| n.id == "b1" || n.id == "c1") {
        node.kind = NodeKind::Immutable;
        node.held = true;
    }
    let mut vcs = StubVcs::new(held);
    vcs.tip = TipCheck::Differs { paths: vec!["flag.txt".into()], more: 0 };
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed, "{:?}", outcome.steps);
    assert_eq!(vcs.tip_asked.borrow().as_slice(), ["cb1..cb1..cc1"]);

    // Landing with the rebase method, GitHub replays every commit of
    // the tip as well: nothing to compare, here as in the plan.
    let rebase = LandOptions { method: Some(MergeMethod::Rebase), ..opts() };
    let by_rebase =
        plan_land(&three("m"), &prs, &forge_repo(), "cloud", &forge, &at_plan(), &rebase)
            .unwrap();
    let mut vcs = StubVcs::new(three("s"));
    vcs.tip = TipCheck::Differs { paths: vec!["flag.txt".into()], more: 0 };
    let outcome = execute_land(&by_rebase, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(vcs.tip_asked.borrow().is_empty());
    assert!(vcs.calls.borrow().iter().any(|c| c == "rebase:b1"));

    // One change left is its own tip: nothing is asked.
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(
        7,
        PrLandState { base_branch: "auth".into(), auto_merge_allowed: false, ..ready_state() },
    );
    let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
    let plan =
        plan_land(&land_snapshot(), &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    let mut vcs = StubVcs::new(post_fetch_snapshot());
    vcs.tip = TipCheck::Differs { paths: vec!["flag.txt".into()], more: 0 };
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(vcs.tip_asked.borrow().is_empty());
}

/// A merge of trunk into a branch whose commits are settled (pushed,
/// and immutable by the user's `immutable_heads()`) is all there is
/// under the branch's bookmark, and it is empty. It is not a change
/// with nothing left to land: the pull request holds the branch's
/// commits, and to close it would be wrong. Land says what is in the
/// way and how the merge reaches the branch. It plans what it planned.
#[test]
fn a_merge_alone_under_a_bookmark_is_sent_to_push_and_not_told_to_close() {
    let mut merge = node(
        "mg",
        "Merge branch 'main' into feature-x",
        NodeKind::Mutable,
        &["a2", "rel"],
        &["feature-x"],
    );
    merge.is_empty = true;
    let snap = snapshot(
        vec![
            merge,
            node("a2", "Parse dates in the importer", NodeKind::Immutable, &["a1"], &[]),
            node("a1", "Add the importer", NodeKind::Immutable, &["m"], &[]),
            node("rel", "release: cut 1.4", NodeKind::Immutable, &["m"], &["main"]),
            node("m", "base", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "rel", SyncState::Synced, true),
            bookmark("feature-x", "mg", SyncState::Ahead, false),
        ],
    );
    let prs = pr_state(vec![open_pr(7, "feature-x", "main")], false);
    let mut forge = StubLandForge::default();
    forge.states.insert(7, ready_state());
    let plan_of = |snap: &RepoSnapshot| {
        plan_land(snap, &prs, &forge_repo(), "feature-x", &forge, &at_plan(), &opts()).unwrap()
    };
    let plan = plan_of(&snap);
    let said: Vec<&str> = plan.blockers.iter().map(|b| b.message.as_str()).collect();
    assert_eq!(
        said,
        ["\u{201c}feature-x\u{201d} and its GitHub branch differ, and Publish does not \
          push the merge under it, which changes nothing itself. Push \
          \u{201c}feature-x\u{201d} from Bookmarks (jj git push -b feature-x) to put the \
          merge on #7's branch, then land"]
    );
    // The user has to act, as before, and nothing is planned, as before.
    assert!(!plan.blockers[0].wait && !plan.blockers[0].fetch);
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);

    // The remote's branch holds a teammate's commit the bookmark
    // lacks: a push would drop it, so it is to come in first.
    let mut beside = snap.clone();
    beside.bookmarks[1].sync = SyncState::Diverged;
    beside.bookmarks[1].remote_has_unmerged = true;
    let plan = plan_of(&beside);
    let said: Vec<&str> = plan.blockers.iter().map(|b| b.message.as_str()).collect();
    assert_eq!(
        said,
        ["\u{201c}feature-x\u{201d} and its GitHub branch differ, and Publish does not \
          push the merge under it, which changes nothing itself. feature-x@origin has \
          commits \u{201c}feature-x\u{201d} lacks, which a push would drop from #7's \
          branch: merge feature-x@origin in, push \u{201c}feature-x\u{201d} from \
          Bookmarks, then land"]
    );

    // An empty change that is no merge is told as it always was.
    let mut emptied = snap.clone();
    emptied.nodes[0].parents.truncate(1);
    emptied.nodes[0].parent_count = 1;
    let plan = plan_of(&emptied);
    let said: Vec<&str> = plan.blockers.iter().map(|b| b.message.as_str()).collect();
    assert_eq!(
        said,
        ["every change under \u{201c}feature-x\u{201d} is empty here, so nothing is left \
          to land through #7, and Publish does not push an empty segment. Close #7 and \
          abandon the change, or give it content; then publish, and land the rest"]
    );
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
}

/// A rebase can leave a change empty: trunk already has what it did.
/// Publish skips a segment like that, so telling the user to publish
/// first would send the two commands back and forth (seen on the
/// sandbox). Land says what is the case instead.
#[test]
fn a_segment_that_came_out_empty_is_not_sent_back_to_publish() {
    let mut snap = land_snapshot();
    // "auth" was rebased here: both changes empty, the bookmark ahead.
    snap.nodes[1].is_empty = true;
    snap.nodes[2].is_empty = true;
    snap.bookmarks[1].sync = SyncState::Ahead;
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(
        plan.blockers.iter().any(|b| {
            b.message.contains("every change under \u{201c}auth\u{201d} is empty here")
                && b.message.contains("Close #1 and abandon the change")
                && !b.message.contains("publish the stack first")
        }),
        "{:?}",
        plan.blockers
    );
    // With content, the usual answer.
    snap.nodes[1].is_empty = false;
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(
        plan.blockers.iter().any(|b| b.message.contains("publish the stack first")),
        "{:?}",
        plan.blockers
    );
}

#[test]
fn execute_refuses_to_push_a_conflicted_rebase() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    // The rebase left b1 conflicted against the squashed trunk.
    let mut post = post_with_mirror();
    post.nodes[0].has_conflict = true;
    let vcs = StubVcs::new(post);

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed, "{:?}", outcome.steps);
    let failed = outcome
        .steps
        .iter()
        .find(|s| s.status == SubmitStepStatus::Failed)
        .expect("the push step failed");
    assert!(matches!(failed.action, LandAction::PushStack { .. }));
    assert!(
        failed.detail.as_deref().unwrap().contains("conflicts"),
        "{:?}",
        failed.detail
    );
    // Nothing was pushed, deleted, or abandoned past the gate.
    assert_eq!(vcs.calls.borrow().as_slice(), ["fetch:origin", "rebase:b1"]);

    // The gate holds for a change someone else's branch holds too:
    // immutable to jj, and still what this push would publish.
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let mut post = post_fetch_snapshot();
    post.nodes[0].has_conflict = true;
    post.nodes[0].kind = NodeKind::Immutable;
    post.nodes[0].held = true;
    let vcs = StubVcs::new(post);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed, "{:?}", outcome.steps);
    assert!(!vcs.calls.borrow().iter().any(|c| c.starts_with("push")));
}

#[test]
fn execute_marks_a_draft_ready_before_merging() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, PrLandState { is_draft: true, ..ready_state() });
    forge.states.insert(7, PrLandState { base_branch: "main".into(), ..ready_state() });
    let plan = {
        let snap = land_snapshot();
        let prs = pr_state(
            vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
            false,
        );
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap()
    };
    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_fetch_snapshot());

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let calls = forge.calls.borrow();
    assert_eq!(
        &calls[..4],
        ["land_state:1", "mark_ready:NODE1", "land_state:1", "merge:1:squash"]
    );
}

#[test]
fn execute_adapts_when_github_already_cleaned_up() {
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let plan = {
        // Plan from the merged-bottom flavor.
        let snap = land_snapshot();
        let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
        let mut planning = StubLandForge::default();
        planning.merged.insert("auth".into(), merged_pr(1, "auth"));
        plan_land(&snap, &prs, &forge_repo(), "profile", &planning, &at_plan(), &opts()).unwrap()
    };
    // After the fetch: delete-on-merge pruned auth and the abandon
    // machinery swept a1/a2; b1 already rebased onto the new trunk;
    // GitHub already retargeted #7.
    let post = snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["s"], &["profile"]),
            node("s", "auth (squash)", NodeKind::Immutable, &["m"], &["main"]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "s", SyncState::Synced, true),
            bookmark("profile", "b1", SyncState::Ahead, false),
        ],
    );
    forge
        .states
        .insert(7, PrLandState { base_branch: "main".into(), ..ready_state() });
    let vcs = StubVcs::new(post);

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(outcome
        .steps
        .iter()
        .all(|s| s.status == SubmitStepStatus::Done));
    // Nothing to rewrite: only the fetch and the push of the (still
    // pending) rebased stack ran.
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        ["fetch:origin", "push:profile:origin"]
    );
    // The polite details tell the story.
    let details: Vec<&str> = outcome
        .steps
        .iter()
        .filter_map(|s| s.detail.as_deref())
        .collect();
    assert!(details.iter().any(|d| d.contains("is already on main")), "{details:?}");
    assert!(details.iter().any(|d| d.contains("already retargeted")), "{details:?}");
    assert!(details.iter().any(|d| d.contains("already gone")), "{details:?}");
    // (The fetch that pruned the branch took its commits with it:
    // they are gone from here, not part of trunk's history.)
    assert!(
        details
            .iter()
            .any(|d| d.contains("need no sweeping") && d.contains("gone from here already")),
        "{details:?}"
    );
}

#[test]
fn execute_stops_when_the_merge_refuses() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    let plan = ready_plan(&forge);
    forge.calls.borrow_mut().clear();
    // The candidate's checks flipped to failing between confirm and run.
    forge.states.insert(
        1,
        PrLandState { checks: ChecksRollup::Failing, ..ready_state() },
    );
    let vcs = StubVcs::new(post_fetch_snapshot());

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert_eq!(outcome.steps[0].status, SubmitStepStatus::Failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("no longer ready"));
    assert!(outcome.steps[1..]
        .iter()
        .all(|s| s.status == SubmitStepStatus::Skipped));
    assert!(vcs.calls.borrow().is_empty(), "nothing local ran");
}

#[test]
fn execute_believes_the_pr_over_a_merge_error() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "main".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    forge.calls.borrow_mut().clear();
    forge.merged_despite_error = true;
    let vcs = StubVcs::new(post_fetch_snapshot());

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("the merge went through"));
}

#[test]
fn execute_refuses_plans_with_blockers() {
    let snap = land_snapshot();
    let prs = pr_state(vec![], false);
    let forge = StubLandForge::default();
    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(!plan.blockers.is_empty());
    let vcs = StubVcs::new(land_snapshot());
    let err = execute_land(&plan, &vcs, &forge).unwrap_err();
    assert!(err.to_string().contains("blockers"));
}

#[test]
fn older_persisted_automation_actions_keep_deserializing() {
    let auto: LandAction = serde_json::from_value(json!({
        "kind": "enableAutoMerge",
        "number": 1,
        "bookmark": "auth",
        "method": "squash"
    }))
    .unwrap();
    assert!(matches!(
        auto,
        LandAction::EnableAutoMerge {
            expected_head: None,
            commit_title: None,
            commit_message: None,
            ..
        }
    ));

    let queue: LandAction = serde_json::from_value(json!({
        "kind": "enqueuePr",
        "number": 1,
        "bookmark": "auth"
    }))
    .unwrap();
    assert!(matches!(
        queue,
        LandAction::EnqueuePr {
            method: MergeMethod::Squash,
            ref expected_head,
            ..
        } if expected_head.is_empty()
    ));
}

#[test]
fn parse_pr_land_state_reads_the_full_shape() {
    let data = json!({
        "repository": {
            "autoMergeAllowed": true,
            "squashMergeAllowed": true,
            "mergeCommitAllowed": false,
            "rebaseMergeAllowed": false,
            "mergeQueue": {
                "id": "Q_1",
                "configuration": { "mergeMethod": "REBASE" }
            },
            "pullRequest": {
                "id": "PR_node1",
                "state": "OPEN",
                "isDraft": false,
                "mergeable": "MERGEABLE",
                "mergeStateStatus": "UNSTABLE",
                "reviewDecision": "APPROVED",
                "isInMergeQueue": false,
                "autoMergeRequest": null,
                "baseRefName": "main",
                "headRefOid": "abc123",
                "commits": { "nodes": [ { "commit": { "statusCheckRollup": { "state": "SUCCESS" } } } ] }
            }
        }
    });
    let state = parse_pr_land_state(&data, 5).unwrap();
    assert_eq!(state.node_id, "PR_node1");
    assert_eq!(state.state, PrState::Open);
    assert_eq!(state.mergeable, Mergeable::Mergeable);
    assert_eq!(state.merge_state, MergeStateStatus::Unstable);
    assert!(state.merge_state.merges_now());
    assert_eq!(state.review, ReviewDecision::Approved);
    assert_eq!(state.checks, ChecksRollup::Passing);
    assert_eq!(state.base_branch, "main");
    assert_eq!(state.head_commit, "abc123");
    assert!(!state.auto_merge_enabled);
    assert!(!state.in_merge_queue);
    assert!(state.auto_merge_allowed);
    assert!(state.queue_on_base);
    assert_eq!(state.queue_method, Some(MergeMethod::Rebase));
    assert!(state.allows_squash);
    assert!(!state.allows_merge);
    assert!(!state.allows_rebase);

    // No rollup, auto-merge on, no queue on the base branch.
    let data = json!({
        "repository": {
            "autoMergeAllowed": false,
            "squashMergeAllowed": true,
            "mergeCommitAllowed": true,
            "rebaseMergeAllowed": true,
            "mergeQueue": null,
            "pullRequest": {
                "id": "PR_node2",
                "state": "MERGED",
                "isDraft": false,
                "mergeable": "UNKNOWN",
                "reviewDecision": null,
                "isInMergeQueue": false,
                "autoMergeRequest": { "enabledAt": "2026-07-01T00:00:00Z" },
                "baseRefName": "main",
                "headRefOid": "def456",
                "commits": { "nodes": [ { "commit": { "statusCheckRollup": null } } ] }
            }
        }
    });
    let state = parse_pr_land_state(&data, 6).unwrap();
    assert_eq!(state.state, PrState::Merged);
    assert_eq!(state.mergeable, Mergeable::Unknown);
    // The field missing entirely reads as unknown, never a parse error.
    assert_eq!(state.merge_state, MergeStateStatus::Unknown);
    assert_eq!(state.review, ReviewDecision::None);
    assert_eq!(state.checks, ChecksRollup::None);
    assert!(state.auto_merge_enabled);
    assert!(!state.queue_on_base);
    assert_eq!(state.queue_method, None);

    // A missing PR is the not-found story, not a parse error.
    let data = json!({ "repository": { "pullRequest": null } });
    assert!(matches!(
        parse_pr_land_state(&data, 9).unwrap_err(),
        ForgeError::NotFound(_)
    ));
}
// ---- A merge is a landing only when the repository says so ----

/// What GitHub reports after a reordered push closed #1: merged, into
/// the branch that used to sit below it, "as" its own head commit.
fn merged_by_reachability(number: u64, head: &str, into: &str) -> PrSummary {
    PrSummary {
        state: PrState::Merged,
        base_branch: into.into(),
        merge_commit: Some("ca2feedface".into()),
        ..open_pr(number, head, into)
    }
}

#[test]
fn a_pull_request_merged_into_another_branch_has_not_landed() {
    // Reproduced on GitHub: a reorder pushed with the old bases in
    // place made GitHub close #1 as merged into "profile". Nothing
    // reached main. The old plan called the segment landed and
    // scheduled its bookmark and changes for deletion.
    let snap = land_snapshot();
    let prs = pr_state(vec![open_pr(7, "profile", "main")], false);
    let mut forge = StubLandForge::default();
    forge
        .merged
        .insert("auth".into(), merged_by_reachability(1, "auth", "profile"));
    // The repository knows that commit, and trunk does not have it.
    let vcs = at_plan().saying("ca2feedface", LandedCheck::Elsewhere);

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    let blocker = &plan.blockers[0];
    assert!(!blocker.wait);
    assert!(
        blocker.message.contains("#1 (auth) is closed as merged")
            && blocker
                .message
                .contains("merged into \u{201c}profile\u{201d}, not \u{201c}main\u{201d}")
            && blocker.message.contains("publish the stack"),
        "{}",
        blocker.message
    );
    // Not shown as merged, and nothing above it lands first.
    assert_eq!(plan.segments[0].status, LandSegmentStatus::Waiting);
    assert_eq!(plan.segments[1].status, LandSegmentStatus::Stacked);
    // The question was about exactly this segment's commits.
    assert_eq!(vcs.asked.borrow().as_slice(), ["ca2feedface:ca1..ca2"]);
}

#[test]
fn a_merge_that_does_not_hold_the_changes_has_not_landed() {
    // Reproduced on GitHub: a bookmark reusing the name of a branch
    // whose pull request merged long ago. The old merge is on trunk;
    // this work is not in it.
    let snap = land_snapshot();
    let prs = pr_state(vec![], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let vcs = at_plan().saying(
        "landed1",
        LandedCheck::Missing {
            paths: vec!["src/new.rs".into(), "src/other.rs".into()],
            more: 3,
        },
    );

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    assert!(
        plan.blockers[0].message.contains(
            "\u{201c}main\u{201d} does not hold everything under \u{201c}auth\u{201d} \
             (src/new.rs, src/other.rs and 3 more)"
        ),
        "{}",
        plan.blockers[0].message
    );
    assert_eq!(plan.segments[0].status, LandSegmentStatus::Waiting);

    // The same with someone else's branch on "auth": its changes are
    // immutable to jj and are still not trunk's history, so the
    // answer is the same one, not the one for a merge that took a
    // branch in and kept nothing of it.
    let mut held = land_snapshot();
    for node in held.nodes.iter_mut().filter(|n| n.id == "a1" || n.id == "a2") {
        node.kind = NodeKind::Immutable;
        node.held = true;
    }
    let again =
        plan_land(&held, &prs, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
    assert_eq!(again.blockers.len(), 1, "{:?}", again.blockers);
    assert_eq!(again.blockers[0].message, plan.blockers[0].message);
}

#[test]
fn a_stray_merge_above_real_ones_does_not_stop_their_reconcile() {
    // auth really landed; profile's "merge" went into another branch.
    let snap = land_snapshot();
    let prs = pr_state(vec![], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.merged.insert(
        "profile".into(),
        PrSummary {
            merge_commit: Some("cb1feedface".into()),
            ..merged_by_reachability(7, "profile", "auth")
        },
    );
    let vcs = at_plan().saying("cb1feedface", LandedCheck::Elsewhere);

    let plan = plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.warnings.iter().any(|w| w.contains("#7 (profile) is closed as merged")),
        "{:?}",
        plan.warnings
    );
    // Only auth is checked, cleaned up and abandoned; profile's
    // changes are rebased onto the new trunk and kept.
    assert_eq!(
        plan.actions,
        vec![
            LandAction::FetchRemote { remote: "origin".into() },
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca1".into(),
                top_commit: "ca2".into(),
            },
            LandAction::RebaseOntoTrunk {
                root_change: "b1".into(),
                moves: 1,
                off: vec!["ca2".into()],
            },
            LandAction::PushStack { bookmarks: vec!["profile".into()] },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
        ]
    );
    assert_eq!(plan.segments[1].status, LandSegmentStatus::Stacked);
}

#[test]
fn a_merge_into_trunk_that_is_not_fetched_yet_plans_the_check() {
    // GitHub says #1 merged into main and names a commit this
    // repository has not fetched, or has but not on its stale trunk:
    // only the fetch can tell, so the plan fetches and then checks.
    let snap = land_snapshot();
    let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    for unknown in [LandedCheck::Unfetched, LandedCheck::Elsewhere] {
        let vcs = at_plan().saying("landed1", unknown);
        let plan =
            plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
        assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
        assert_eq!(
            &plan.actions[..2],
            [
                LandAction::FetchRemote { remote: "origin".into() },
                LandAction::CheckLanded {
                    number: 1,
                    bookmark: "auth".into(),
                    bottom_commit: "ca1".into(),
                    top_commit: "ca2".into(),
                },
            ]
        );
    }
}

#[test]
fn a_failed_landing_check_stops_before_anything_is_rewritten() {
    let snap = land_snapshot();
    let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    forge.calls.borrow_mut().clear();

    let cases = [
        (LandedCheck::Elsewhere, "is not part of \u{201c}main\u{201d}"),
        (
            LandedCheck::Missing { paths: vec!["a.rs".into()], more: 0 },
            "does not hold everything under \u{201c}auth\u{201d} (a.rs)",
        ),
        (LandedCheck::Unfetched, "the fetch did not bring that commit"),
    ];
    for (answer, story) in cases {
        // After the fetch the repository gives a different answer
        // than planning could.
        let vcs = StubVcs::new(post_fetch_snapshot()).saying("landed1", answer);
        let outcome = execute_land(&plan, &vcs, &forge).unwrap();
        assert!(outcome.failed);
        let failed = outcome
            .steps
            .iter()
            .find(|s| s.status == SubmitStepStatus::Failed)
            .expect("a failed step");
        assert!(matches!(failed.action, LandAction::CheckLanded { number: 1, .. }));
        let detail = failed.detail.as_deref().unwrap();
        assert!(detail.contains(story), "{detail}");
        assert!(
            detail.contains("nothing was rebased, pushed or cleaned up"),
            "{detail}"
        );
        // The fetch ran. No rebase, push, delete or abandon did, and
        // GitHub was asked to change nothing.
        assert_eq!(vcs.calls.borrow().as_slice(), ["fetch:origin"]);
        assert!(
            forge
                .calls
                .borrow()
                .iter()
                .all(|call| call.starts_with("land_state:")),
            "{:?}",
            forge.calls
        );
        forge.calls.borrow_mut().clear();
    }
}

#[test]
fn the_runs_own_merge_is_checked_too() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    // GitHub merged #1, and trunk still lacks a file of it.
    let vcs = StubVcs::new(post_fetch_snapshot()).saying(
        "landed1",
        LandedCheck::Missing { paths: vec!["auth/session.rs".into()], more: 0 },
    );

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert_eq!(outcome.steps[0].status, SubmitStepStatus::Done); // the merge
    assert_eq!(outcome.steps[2].status, SubmitStepStatus::Failed); // the check
    assert!(outcome.steps[3..]
        .iter()
        .all(|s| s.status == SubmitStepStatus::Skipped));
    assert_eq!(vcs.calls.borrow().as_slice(), ["fetch:origin"]);
    assert!(!forge.calls.borrow().iter().any(|c| c.starts_with("retarget")));
}

#[test]
fn a_branch_that_moved_on_github_blocks_the_merge() {
    // Reproduced on GitHub: someone merged the pull request above
    // into this one's branch. The bookmark still reads "synced" (no
    // fetch since), and GitHub's own head would have been the lease.
    let snap = land_snapshot();
    let prs = pr_state(vec![open_pr(1, "auth", "main")], false);
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            head_commit: "bd4aafaa792eafce7f2216938b97facbb08b1ecc".into(),
            ..ready_state()
        },
    );

    let plan = plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    assert!(
        plan.blockers[0]
            .message
            .contains("#1's branch on GitHub is at bd4aafaa, not at ca2 where \u{201c}auth\u{201d} is here"),
        "{}",
        plan.blockers[0].message
    );
}

#[test]
fn a_rebase_merge_leaves_no_divergent_copies_behind() {
    // Reproduced on GitHub: a rebase merge keeps jj's change ids, so
    // after the fetch each landed change exists twice, and the copy
    // here answers to its commit id. The old sweep looked the planned
    // change ids up, found only trunk's twins, and abandoned nothing.
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let plan = {
        let snap = land_snapshot();
        let prs = pr_state(vec![], false);
        let mut planning = StubLandForge::default();
        planning.merged.insert("auth".into(), merged_pr(1, "auth"));
        plan_land(&snap, &prs, &forge_repo(), "auth", &planning, &at_plan(), &opts()).unwrap()
    };
    let divergent = |id: &str, change: &str, kind: NodeKind, parent: &str| GraphNode {
        change_id: change.into(),
        commit_id: id.into(),
        is_divergent: true,
        held: false,
        old_copies_held: false,
        ..node(id, "auth", kind, &[parent], &[])
    };
    let post = snapshot(
        vec![
            // Trunk's replayed commits, immutable, same change ids.
            divergent("f00d2", "a2", NodeKind::Immutable, "f00d1"),
            divergent("f00d1", "a1", NodeKind::Immutable, "m"),
            // The copies here, mutable, keyed by commit id.
            divergent("ca2", "a2", NodeKind::Mutable, "ca1"),
            divergent("ca1", "a1", NodeKind::Mutable, "m"),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![bookmark("main", "f00d2", SyncState::Synced, true)],
    );
    let vcs = StubVcs::new(post);

    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        ["fetch:origin", "abandon:ca2,ca1"]
    );
}

// ---- GitHub's own stacks ----

/// The land snapshot with both bookmarks in sync with GitHub.
fn stacked_snapshot() -> RepoSnapshot {
    let mut snap = land_snapshot();
    snap.bookmarks[2].sync = SyncState::Synced;
    snap
}

/// #1 (auth) and #7 (profile) linked as GitHub stack 90.
fn stacked_prs() -> RepoPrState {
    pr_state(
        vec![
            PrSummary { stack: seat(1, 2), ..open_pr(1, "auth", "main") },
            PrSummary {
                stack: seat(2, 2),
                head_commit: "cb1feedface".into(),
                ..open_pr(7, "profile", "auth")
            },
        ],
        false,
    )
}

fn stacked_forge() -> StubLandForge {
    let mut forge = StubLandForge::default();
    forge
        .states
        .insert(1, PrLandState { stack: seat(1, 2), ..ready_state() });
    forge.states.insert(
        7,
        PrLandState {
            stack: seat(2, 2),
            base_branch: "auth".into(),
            head_commit: "cb1feedface".into(),
            ..ready_state()
        },
    );
    forge.stack_below.insert(7, vec![1]);
    forge
}

#[test]
fn a_github_stack_lands_everything_ready_in_one_request() {
    let snap = stacked_snapshot();
    let forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions,
        vec![
            // One request for the top; #1 rides along, with its lease.
            LandAction::MergePr {
                number: 7,
                bookmark: "profile".into(),
                method: MergeMethod::Squash,
                expected_head: "cb1feedface".into(),
                commit_title: Some("PR 7 (#7)".into()),
                commit_message: Some("profile: avatars".into()),
                with: vec![LandsWith {
                    number: 1,
                    bookmark: "auth".into(),
                    expected_head: "ca2feedface".into(),
                }],
                stack: Some(90),
            },
            LandAction::FetchRemote { remote: "origin".into() },
            // Each landed pull request is checked on its own.
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca1".into(),
                top_commit: "ca2".into(),
            },
            LandAction::CheckLanded {
                number: 7,
                bookmark: "profile".into(),
                bottom_commit: "cb1".into(),
                top_commit: "cb1".into(),
            },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::CleanupBookmark {
                bookmark: "profile".into(),
                commit: "cb1".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "profile".into(),
                change_ids: vec!["b1".into()],
                commits: vec!["cb1".into()],
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
        ]
    );
    assert!(plan
        .segments
        .iter()
        .all(|s| s.status == LandSegmentStatus::Landing));
    assert!(
        plan.warnings.iter().any(|w| w.contains("#1 and #7 in one request")),
        "{:?}",
        plan.warnings
    );

    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let calls = forge.calls.borrow();
    // The stacked endpoint, once, for the top; never the plain one.
    assert_eq!(
        calls.iter().filter(|c| c.starts_with("merge")).collect::<Vec<_>>(),
        ["merge_stacked:7:squash"]
    );
    assert_eq!(
        outcome.steps[0].detail.as_deref(),
        Some("Merged #1 and #7 into main (GitHub stack 90)")
    );
    assert_eq!(
        vcs.asked.borrow().as_slice(),
        ["landed1:ca1..ca2", "landed7:cb1..cb1"]
    );
}

#[test]
fn a_github_stack_run_stops_at_the_first_pull_request_not_ready() {
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    // #7's checks are still running: #1 lands alone this round.
    forge.states.get_mut(&7).unwrap().checks = ChecksRollup::Pending;
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.actions,
        vec![
            LandAction::MergePr {
                number: 1,
                bookmark: "auth".into(),
                method: MergeMethod::Squash,
                expected_head: "ca2feedface".into(),
                commit_title: Some("PR 1 (#1)".into()),
                commit_message: Some("auth: login flow\n\nauth: sessions".into()),
                with: vec![],
                stack: Some(90),
            },
            // GitHub rebases and pushes #7 itself; wait for that
            // before fetching.
            LandAction::AwaitRestack {
                number: 7,
                bookmark: "profile".into(),
                from_head: "cb1feedface".into(),
                merged_here: true,
            },
            LandAction::FetchRemote { remote: "origin".into() },
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca1".into(),
                top_commit: "ca2".into(),
            },
            // No retarget (GitHub refuses one inside a stack and does
            // it itself); the rebase and push stay, and find nothing
            // to do when GitHub got there first.
            LandAction::RebaseOntoTrunk {
                root_change: "b1".into(),
                moves: 1,
                off: vec!["ca2".into()],
            },
            LandAction::PushStack { bookmarks: vec!["profile".into()] },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
            // And no auto-merge coda: Jiji merges a stack itself.
        ]
    );
    assert_eq!(plan.segments[0].status, LandSegmentStatus::Landing);
    assert_eq!(plan.segments[1].status, LandSegmentStatus::Stacked);

    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(forge
        .calls
        .borrow()
        .contains(&"await_restack:7:cb1feedface".to_owned()));
    assert_eq!(
        outcome.steps[1].detail.as_deref(),
        Some("GitHub rebased the rest of the stack onto main")
    );
}

#[test]
fn a_restack_github_has_not_made_yet_stops_the_run_that_merged() {
    // The merge is seconds old and GitHub has neither moved #7's
    // branch nor called it conflicting. It is about to move it: a
    // rebase and push from here would leave two copies.
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    forge.states.get_mut(&7).unwrap().checks = ChecksRollup::Pending;
    forge.restack_stalls = true;
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed, "{:?}", outcome.steps);
    assert_eq!(outcome.steps[0].status, SubmitStepStatus::Done);
    assert_eq!(outcome.steps[1].status, SubmitStepStatus::Failed);
    let story = outcome.steps[1].detail.as_deref().unwrap();
    assert!(
        story.contains("GitHub has not rebased #7 yet") && story.contains("land again"),
        "{story}"
    );
    // Nothing was fetched, rebased or pushed.
    assert!(vcs.calls.borrow().is_empty(), "{:?}", vcs.calls);
}

#[test]
fn a_restack_github_refuses_is_made_here() {
    // Seen on the sandbox (R4b): when the rebase would conflict,
    // GitHub leaves the branch and marks the pull request dirty.
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    forge.states.get_mut(&7).unwrap().checks = ChecksRollup::Pending;
    forge.restack_conflicts = true;
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let story = outcome.steps[1].detail.as_deref().unwrap();
    assert!(story.contains("GitHub cannot rebase #7: it conflicts"), "{story}");
    assert!(vcs.calls.borrow().contains(&"rebase:b1".to_owned()));
}

#[test]
fn a_restack_still_missing_on_a_later_run_is_made_here() {
    // #1 merged before this run began (an earlier run stopped at the
    // wait, or someone merged on github.com). A branch GitHub has
    // still not moved by the end of another wait is one it is leaving
    // alone.
    let snap = stacked_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert(
        "auth".into(),
        PrSummary { stack: seat(1, 2), ..merged_pr(1, "auth") },
    );
    forge.restack_stalls = true;
    let prs = pr_state(
        vec![PrSummary {
            stack: seat(2, 2),
            head_commit: "cb1feedface".into(),
            ..open_pr(7, "profile", "main")
        }],
        false,
    );
    forge.states.insert(
        7,
        PrLandState { stack: seat(2, 2), head_commit: "cb1feedface".into(), ..ready_state() },
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("GitHub has left #7 as it was"));
    assert!(vcs.calls.borrow().contains(&"rebase:b1".to_owned()));
    assert!(vcs.calls.borrow().contains(&"push:profile:origin".to_owned()));
}

#[test]
fn a_wait_in_a_github_stack_is_reported_not_handed_to_auto_merge() {
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    forge.states.get_mut(&1).unwrap().checks = ChecksRollup::Pending;
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    assert!(plan.blockers[0].wait);
    // What Jiji does about it. Nothing here tells anyone to land
    // again: `watch` sits through it, and `land` says so itself.
    assert_eq!(
        plan.blockers[0].message,
        "#1's checks are still running \u{2014} Jiji merges a GitHub stack itself when \
         it settles"
    );
}

#[test]
fn a_declined_stacked_merge_names_every_pull_request_and_says_nothing_merged() {
    // GitHub answers the merge of #7, with #1 below it, with "failed".
    // It merges a stack all or none, so neither merged.
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    forge.merge_fails = true;
    let plan = plan_land(
        &snap,
        &stacked_prs(),
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert_eq!(
        outcome.steps[0].detail.as_deref(),
        Some(
            "GitHub did not merge #1 and #7. Nothing was merged: a GitHub stack merges \
             all or none. GitHub's reason: Required status check \"test\" is expected."
        )
    );
    // Nothing after the merge ran.
    assert!(vcs.calls.borrow().is_empty(), "{:?}", vcs.calls.borrow());
}

#[test]
fn bypass_in_a_github_stack_merges_the_bottom_alone() {
    let snap = stacked_snapshot();
    let forge = stacked_forge();
    let options = LandOptions { bypass: true, ..opts() };
    let plan = plan_land(
        &snap,
        &stacked_prs(),
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &options,
    )
    .unwrap();
    assert!(matches!(
        &plan.actions[0],
        LandAction::MergePr { number: 1, with, stack: Some(90), .. } if with.is_empty()
    ));
    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_fetch_snapshot());
    execute_land(&plan, &vcs, &forge).unwrap();
    assert!(forge
        .calls
        .borrow()
        .contains(&"merge_stacked:1:squash:bypass".to_owned()));
}

#[test]
fn a_stack_that_changed_since_the_plan_refuses_the_merge() {
    // Planned as a plain chain; linked on github.com before the run.
    // The plain endpoint would be refused, and a stacked merge of the
    // bottom is a different thing from what was confirmed.
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    forge.states.get_mut(&1).unwrap().stack = seat(1, 2);
    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("the GitHub stack around #1 changed"));
    assert!(!forge.calls.borrow().iter().any(|c| c.starts_with("merge")));

    // The other way round: planned as a stack of two, dissolved since.
    // Merging #7 through the plain endpoint would land it in "auth".
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    forge.states.get_mut(&7).unwrap().stack = None;
    forge.states.get_mut(&1).unwrap().stack = None;
    forge.calls.borrow_mut().clear();
    let outcome = execute_land(&plan, &StubVcs::new(post_fetch_snapshot()), &forge).unwrap();
    assert!(outcome.failed);
    assert!(!forge.calls.borrow().iter().any(|c| c.starts_with("merge")));
}

#[test]
fn a_lower_pull_request_that_moved_refuses_the_stacked_merge() {
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    // Something pushed to #1's branch after the plan was read.
    forge.states.get_mut(&1).unwrap().head_commit = "0ddba11".into();
    forge.calls.borrow_mut().clear();
    let outcome = execute_land(&plan, &StubVcs::new(post_fetch_snapshot()), &forge).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("#1's branch moved"));
    assert!(!forge.calls.borrow().iter().any(|c| c.starts_with("merge")));
}

#[test]
fn reconciling_a_github_stack_waits_for_its_restack_only_when_needed() {
    // #1 merged on github.com; #7 is next in the same stack.
    let snap = stacked_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert(
        "auth".into(),
        PrSummary { stack: seat(1, 2), ..merged_pr(1, "auth") },
    );
    let seated = |head: &str| {
        pr_state(
            vec![PrSummary {
                stack: seat(2, 2),
                head_commit: head.into(),
                ..open_pr(7, "profile", "main")
            }],
            false,
        )
    };
    // GitHub still shows the commit that is here: it has not pushed
    // its rebase yet, so the run waits for it before fetching.
    let plan = plan_land(
        &snap,
        &seated("cb1feedface"),
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert_eq!(
        plan.actions[0],
        LandAction::AwaitRestack {
            number: 7,
            bookmark: "profile".into(),
            from_head: "cb1feedface".into(),
            merged_here: false,
        }
    );
    assert!(!plan
        .actions
        .iter()
        .any(|a| matches!(a, LandAction::RetargetPr { .. } | LandAction::EnableAutoMerge { .. })));

    // GitHub's branch already differs from the bookmark here: it has
    // moved, and the fetch brings it.
    let plan = plan_land(
        &snap,
        &seated("9a11ed0"),
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert_eq!(
        plan.actions[0],
        LandAction::FetchRemote { remote: "origin".into() }
    );

    // The next pull request in the stack has no bookmark here: nothing
    // of it is rebased or pushed from here, so there is nothing to
    // wait for.
    let prs = pr_state(
        vec![PrSummary {
            stack: seat(2, 2),
            head_commit: "cb1feedface".into(),
            ..open_pr(9, "someone-elses", "main")
        }],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert_eq!(
        plan.actions[0],
        LandAction::FetchRemote { remote: "origin".into() }
    );
}

/// #1 (auth) is a plain pull request on main. #7 (profile) sits on it
/// here, and on GitHub it is the whole of stack 90 (1 of 1), based on
/// main.
fn mixed_prs() -> RepoPrState {
    pr_state(
        vec![
            open_pr(1, "auth", "main"),
            PrSummary {
                stack: seat(1, 1),
                head_commit: "cb1feedface".into(),
                ..open_pr(7, "profile", "main")
            },
        ],
        false,
    )
}

fn mixed_forge() -> StubLandForge {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(
        7,
        PrLandState {
            stack: seat(1, 1),
            base_branch: "main".into(),
            head_commit: "cb1feedface".into(),
            ..ready_state()
        },
    );
    forge
}

#[test]
fn a_plain_pull_request_under_a_github_stack_merges_plainly_and_arms_nothing() {
    // #1 merges alone, through the plain endpoint. #7 above it is in
    // a GitHub stack based on main: nothing is retargeted, nothing
    // waits for GitHub to restack it, and it is not handed to
    // auto-merge.
    let snap = stacked_snapshot();
    let forge = mixed_forge();
    let plan = plan_land(
        &snap,
        &mixed_prs(),
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(matches!(
        &plan.actions[0],
        LandAction::MergePr { number: 1, with, stack: None, .. } if with.is_empty()
    ));
    assert!(
        !plan.actions.iter().any(|a| matches!(
            a,
            LandAction::EnableAutoMerge { .. }
                | LandAction::RetargetPr { .. }
                | LandAction::AwaitRestack { .. }
        )),
        "{:?}",
        plan.actions
    );
    forge.calls.borrow_mut().clear();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let calls = forge.calls.borrow();
    assert_eq!(
        calls
            .iter()
            .filter(|c| c.starts_with("merge"))
            .collect::<Vec<_>>(),
        ["merge:1:squash"]
    );
    assert!(
        !calls.iter().any(|c| c.starts_with("auto_merge")),
        "{calls:?}"
    );
}

#[test]
fn reconciling_a_merge_under_a_github_stack_arms_no_auto_merge() {
    // #1 merged on github.com; #7 above it is in a GitHub stack, its
    // checks running. The reconcile rebases and pushes #7 and hands
    // it to nothing.
    let snap = stacked_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(
        7,
        PrLandState {
            stack: seat(1, 1),
            base_branch: "main".into(),
            head_commit: "cb1feedface".into(),
            checks: ChecksRollup::Pending,
            ..ready_state()
        },
    );
    let prs = pr_state(
        vec![PrSummary {
            stack: seat(1, 1),
            head_commit: "cb1feedface".into(),
            ..open_pr(7, "profile", "main")
        }],
        false,
    );
    let plan = plan_land(
        &snap,
        &prs,
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert!(!plan.actions.is_empty());
    assert!(
        !plan.actions.iter().any(|a| matches!(
            a,
            LandAction::EnableAutoMerge { .. } | LandAction::RetargetPr { .. }
        )),
        "{:?}",
        plan.actions
    );
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(!forge
        .calls
        .borrow()
        .iter()
        .any(|c| c.starts_with("auto_merge")));

    // The same when the list of pull requests was read before #7 was
    // linked: the fresh look at #7 finds the stack.
    let listed_before = pr_state(
        vec![PrSummary {
            head_commit: "cb1feedface".into(),
            ..open_pr(7, "profile", "main")
        }],
        false,
    );
    let plan = plan_land(
        &snap,
        &listed_before,
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert!(
        !plan
            .actions
            .iter()
            .any(|a| matches!(a, LandAction::EnableAutoMerge { .. })),
        "{:?}",
        plan.actions
    );
}

#[test]
fn a_pull_request_linked_into_a_github_stack_after_the_plan_is_not_armed() {
    // Planned while #7 was a plain pull request: the hand-off is
    // planned.
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(
        7,
        PrLandState {
            base_branch: "auth".into(),
            ..ready_state()
        },
    );
    let plan = ready_plan(&forge);
    assert!(plan
        .actions
        .iter()
        .any(|a| matches!(a, LandAction::EnableAutoMerge { .. })));
    // Run once #7 is linked into a GitHub stack, as its bottom: based
    // on trunk, its checks running again, blocked meanwhile.
    let mut later = StubLandForge::default();
    later.states.insert(1, ready_state());
    later.states.insert(
        7,
        PrLandState {
            base_branch: "main".into(),
            stack: seat(1, 1),
            checks: ChecksRollup::Pending,
            merge_state: MergeStateStatus::Blocked,
            ..ready_state()
        },
    );
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &later).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(!later
        .calls
        .borrow()
        .iter()
        .any(|c| c.starts_with("auto_merge")));
    let last = outcome.steps.last().unwrap();
    assert!(matches!(last.action, LandAction::EnableAutoMerge { .. }));
    assert_eq!(
        last.detail.as_deref(),
        Some(
            "#7 is in a GitHub stack now, which Jiji merges itself \u{2014} run Land again \
             when its checks pass"
        )
    );
}

#[test]
fn a_working_copy_above_a_github_stack_ends_on_trunk_once_the_stack_lands() {
    // @ is a change of its own on "profile", in no pull request. The
    // whole stack lands in one request.
    let snap = snapshot(
        vec![
            node("w", "settings: draft", NodeKind::WorkingCopy, &["b1"], &[]),
            node(
                "b1",
                "profile: avatars",
                NodeKind::Mutable,
                &["a2"],
                &["profile"],
            ),
            node(
                "a2",
                "auth: sessions",
                NodeKind::Mutable,
                &["a1"],
                &["auth"],
            ),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
        ],
    );
    let forge = stacked_forge();
    let plan = plan_land(
        &snap,
        &stacked_prs(),
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(
        plan.actions.contains(&LandAction::RebaseOntoTrunk {
            root_change: "w".into(),
            moves: 1,
            off: vec!["cb1".into()],
        }),
        "{:?}",
        plan.actions
    );
    // After the fetch: GitHub squashed #1, then #7, onto main.
    let post = snapshot(
        vec![
            node("w", "settings: draft", NodeKind::WorkingCopy, &["b1"], &[]),
            node(
                "b1",
                "profile: avatars",
                NodeKind::Mutable,
                &["a2"],
                &["profile"],
            ),
            node(
                "a2",
                "auth: sessions",
                NodeKind::Mutable,
                &["a1"],
                &["auth"],
            ),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node(
                "s7",
                "profile (squash)",
                NodeKind::Immutable,
                &["s1"],
                &["main"],
            ),
            node("s1", "auth (squash)", NodeKind::Immutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "s7", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
        ],
    );
    let vcs = StubVcs::new(post);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    // Moved off the top of the stack before anything is abandoned.
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        [
            "fetch:origin",
            "rebase:w",
            "delete:auth",
            "push:auth:origin",
            "delete:profile",
            "push:profile:origin",
            "abandon:cb1",
            "abandon:ca2,ca1"
        ]
    );
    assert_eq!(vcs.rebased_off.borrow().as_slice(), ["w@origin off cb1"]);
    // @ is the same change, on the new trunk, and the stack is gone
    // from under it.
    let after = vcs.snapshot().unwrap();
    assert_eq!(after.working_copy, "w");
    let ids: Vec<&str> = after.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, ["w", "s7", "s1", "m"]);
    assert_eq!(
        after.nodes[0].parents,
        ["s7"],
        "on trunk, not on what was below the stack"
    );
    assert_eq!(
        after.nodes[0].commit_id, "cw",
        "and not rewritten by the abandon"
    );
}

// ---- Round 2: what the first reviews found ----

#[test]
fn a_merge_in_a_github_stack_waits_for_unpublished_work_above_it() {
    // Reproduced on GitHub (R2): #1 merged while "profile" had an
    // edit here that was not on GitHub. GitHub rebased its own copy
    // of the branch; after the fetch the change was divergent, the
    // bookmark conflicted, and the push refused.
    let snap = land_snapshot(); // "profile" is ahead of its remote
    let forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert_eq!(plan.blockers.len(), 1, "{:?}", plan.blockers);
    let blocker = &plan.blockers[0];
    assert!(!blocker.wait && !blocker.fetch);
    assert!(
        blocker.message.contains("\u{201c}profile\u{201d} (#7) differs here from its branch")
            && blocker.message.contains("publish first"),
        "{}",
        blocker.message
    );
    assert_eq!(plan.segments[0].status, LandSegmentStatus::Waiting);

    // The same chain not linked as a GitHub stack: Jiji does the
    // rebase itself, from the one copy there is, and #1 lands.
    let mut plain = StubLandForge::default();
    plain.states.insert(1, ready_state());
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &plain, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(matches!(plan.actions[0], LandAction::MergePr { number: 1, .. }));
}

/// A pull request from a fork has a branch name too, and it may be
/// the name of a bookmark here. It is never taken for that bookmark's:
/// not as the unpublished work that makes a merge below it wait, and
/// not as the branch whose rebase by GitHub is waited for.
#[test]
fn a_forks_pull_request_above_in_a_github_stack_is_not_a_bookmark_here() {
    let snap = land_snapshot(); // "profile" is ahead of its remote
    let from_a_fork = |base: &str| PrSummary {
        stack: seat(2, 2),
        head_owner: Some("a-fork".into()),
        author: Some("sam".into()),
        ..open_pr(19, "profile", base)
    };
    // Before a merge: nothing of "profile" here is in that stack.
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState { stack: seat(1, 2), ..ready_state() },
    );
    let prs = pr_state(
        vec![
            PrSummary { stack: seat(1, 2), ..open_pr(1, "auth", "main") },
            from_a_fork("auth"),
        ],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(
        !plan.blockers.iter().any(|b| b.message.contains("differs here from its branch")),
        "{:?}",
        plan.blockers
    );

    // After a merge made on github.com: no wait for a rebase of a
    // branch that is not here, and no word about two copies.
    let mut forge = StubLandForge::default();
    forge.merged.insert(
        "auth".into(),
        PrSummary { stack: seat(1, 2), ..merged_pr(1, "auth") },
    );
    let prs = pr_state(vec![from_a_fork("main")], false);
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(
        !plan.warnings.iter().any(|w| w.contains("differs here from its branch")),
        "{:?}",
        plan.warnings
    );
    assert!(
        !plan.actions.iter().any(|a| matches!(a, LandAction::AwaitRestack { .. })),
        "{:?}",
        plan.actions
    );
}

#[test]
fn a_merge_someone_else_made_below_unpublished_work_is_reconciled_with_a_warning() {
    // #1 merged on github.com. Nothing here can stop GitHub's rebase
    // of "profile" any more, and refusing to reconcile would leave no
    // way through (the second Land of R2 is what finished the job).
    let snap = land_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert(
        "auth".into(),
        PrSummary { stack: seat(1, 2), ..merged_pr(1, "auth") },
    );
    let prs = pr_state(
        vec![PrSummary {
            stack: seat(2, 2),
            head_commit: "9a11ed0".into(),
            ..open_pr(7, "profile", "main")
        }],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(plan.actions[0], LandAction::FetchRemote { remote: "origin".into() });
    assert!(
        plan.warnings.iter().any(|w| w.contains("\u{201c}profile\u{201d} (#7) differs here")
            && w.contains("the change exists twice")),
        "{:?}",
        plan.warnings
    );

    // After the fetch the change answers to two commit ids. The run
    // checks the landing, then stops before it rewrites anything.
    let twice = |id: &str, parent: &str, bookmarks: &[&str]| GraphNode {
        change_id: "b1".into(),
        commit_id: id.into(),
        is_divergent: true,
        held: false,
        old_copies_held: false,
        ..node(id, "profile: avatars", NodeKind::Mutable, &[parent], bookmarks)
    };
    let post = snapshot(
        vec![
            twice("9a11ed0", "s", &[]),
            twice("cb1", "a2", &["profile"]),
            node("a2", "auth: sessions", NodeKind::Mutable, &["a1"], &["auth"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node("s", "auth (squash)", NodeKind::Immutable, &["m"], &["main"]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "s", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "cb1", SyncState::Diverged, false),
        ],
    );
    let vcs = StubVcs::new(post);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    let failed = outcome
        .steps
        .iter()
        .find(|s| s.status == SubmitStepStatus::Failed)
        .unwrap();
    assert!(matches!(failed.action, LandAction::RebaseOntoTrunk { .. }));
    let story = failed.detail.as_deref().unwrap();
    assert!(
        story.contains("b1 exists more than once here now (9a11ed0, cb1)")
            && story.contains("Nothing was rebased or pushed"),
        "{story}"
    );
    assert_eq!(vcs.calls.borrow().as_slice(), ["fetch:origin"]);
    assert!(outcome
        .steps
        .iter()
        .any(|s| matches!(s.action, LandAction::CheckLanded { .. })
            && s.status == SubmitStepStatus::Done));
}

#[test]
fn a_held_copy_disappearing_at_fetch_does_not_lose_a_rebase_root() {
    let mut before = land_snapshot();
    let root = &mut before.nodes[0];
    root.id = root.commit_id.clone();
    root.is_divergent = true;
    root.old_copies_held = true;
    before.bookmarks[2].target = root.id.clone();
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(
        7,
        PrLandState {
            base_branch: "auth".into(),
            ..ready_state()
        },
    );
    let plan = plan_land(
        &before,
        &prs,
        &forge_repo(),
        "profile",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(vcs.calls.borrow().iter().any(|c| c == "rebase:b1"));
    assert_eq!(plan.segments[1].change_ids, ["b1"]);
    assert!(!outcome.failed, "{:?}", outcome.steps);
}

/// Seen on the sandbox: the stack was reordered and published after
/// someone else had built on it, and Land's own fetch then brought
/// their branch, with the old commits of the stack's changes under
/// it. Each change of the stack has two commits from then on, and
/// the old one is theirs to keep: nothing here can abandon it. The
/// rebase used to stop with "abandon the copy you do not want", after
/// the merge and the retargets. It goes on with the commit that is
/// the user's.
#[test]
fn a_fetch_that_brings_old_copies_someone_else_built_on_does_not_stop_the_rebase() {
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let plan = ready_plan(&forge);
    assert!(plan.actions.iter().any(
        |a| matches!(a, LandAction::RebaseOntoTrunk { root_change, .. } if root_change == "b1")
    ));
    // After the fetch: b1's change answers to its commit id, and the
    // other commit of it is not drawn here (it is their branch's).
    let after = |old_copies_held: bool| {
        let mut post = post_fetch_snapshot();
        post.nodes[0].id = "cb1".into();
        post.nodes[0].commit_id = "cb1".into();
        post.nodes[0].change_id = "b1".into();
        post.nodes[0].is_divergent = true;
        post.nodes[0].old_copies_held = old_copies_held;
        post.bookmarks[2].target = "cb1".into();
        post
    };
    let vcs = StubVcs::new(after(true));
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    let rebase = outcome
        .steps
        .iter()
        .find(|s| matches!(s.action, LandAction::RebaseOntoTrunk { .. }))
        .unwrap();
    assert_eq!(rebase.status, SubmitStepStatus::Done, "{:?}", rebase.detail);
    // By the id it answers to now.
    assert!(vcs.calls.borrow().iter().any(|c| c == "rebase:cb1"), "{:?}", vcs.calls.borrow());

    // A second commit that is not someone else's to keep is still a
    // divergence to resolve first, and the run stops as before.
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let vcs = StubVcs::new(after(false));
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    let failed = outcome
        .steps
        .iter()
        .find(|s| s.status == SubmitStepStatus::Failed)
        .unwrap();
    assert!(
        failed.detail.as_deref().unwrap().contains("b1 exists more than once here now (cb1)"),
        "{:?}",
        failed.detail
    );
    assert!(!vcs.calls.borrow().iter().any(|c| c.starts_with("rebase")));
}

#[test]
fn cleanup_leaves_what_changed_after_the_plan_was_made() {
    // A valid squash of "auth" is planned for cleanup. Before the run
    // gets there, a2 is amended (same change, another commit, a new
    // file) and "auth" follows it.
    let snap = land_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let prs = pr_state(vec![], false);
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert_eq!(
        &plan.actions[plan.actions.len() - 2..],
        [
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into(), "a1".into()],
                commits: vec!["ca2".into(), "ca1".into()],
            },
        ]
    );

    // (b1 keeps its own commit: the shared fixture gives it the id
    // of a pushed rebase, which a real snapshot could not shorten to
    // the same prefix as a2's.)
    let after = |a2_commit: &str| {
        let mut post = post_fetch_snapshot();
        post.nodes[0].commit_id = "cb1".into();
        post.nodes[1].commit_id = a2_commit.into();
        post
    };
    let vcs = StubVcs::new(after("edited99")); // a2, amended
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let detail = |wanted: fn(&LandAction) -> bool| {
        outcome
            .steps
            .iter()
            .find(|s| wanted(&s.action))
            .and_then(|s| s.detail.clone())
            .unwrap()
    };
    let bookmark_story = detail(|a| matches!(a, LandAction::CleanupBookmark { .. }));
    assert!(
        bookmark_story.contains("points at edited99 now, not at ca2")
            && bookmark_story.contains("left in place"),
        "{bookmark_story}"
    );
    let abandon_story = detail(|a| matches!(a, LandAction::AbandonLanded { .. }));
    assert!(
        abandon_story.contains("a2 changed here after this plan was made"),
        "{abandon_story}"
    );
    // The bookmark was not deleted here or on the remote, and only
    // the commit that was checked and is still here was abandoned.
    // a2, edited, sat on a1: it goes onto trunk before a1 is
    // abandoned, so its tree keeps what landed.
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        ["fetch:origin", "rebase:b1", "rebase:a2", "abandon:ca1"]
    );

    // Untouched, both go.
    let vcs = StubVcs::new(after("ca2"));
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        ["fetch:origin", "rebase:b1", "delete:auth", "push:auth:origin", "abandon:ca2,ca1"]
    );

    // An edit the working copy had not recorded when the run looked
    // is caught by the backend: it refuses, and the step says so.
    let mut vcs = StubVcs::new(after("ca2"));
    vcs.abandon_refuses = true;
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    let story = outcome.steps.last().unwrap().detail.as_deref().unwrap();
    // By then "auth" is deleted, here and on the remote: no later
    // Land can be pointed at these commits, and the step says what is
    // left to do by hand without telling anyone to abandon an edit.
    assert!(
        story.contains("has been rewritten")
            && story.contains("nothing was abandoned")
            && story.contains("Land will not come back for a2, a1")
            && story.contains("or was added to them since")
            && !story.contains("land again"),
        "{story}"
    );
}

#[test]
fn a_stacked_pull_request_closed_into_the_branch_below_is_told_as_that() {
    // #7 sits in GitHub stack 90 on main, and GitHub closed it as
    // merged because its head turned up inside "auth", the branch
    // below it. The stack's base says main; the truth is "auth".
    let snap = land_snapshot();
    let prs = pr_state(vec![open_pr(1, "auth", "main")], false);
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.merged.insert(
        "profile".into(),
        PrSummary {
            stack: seat(2, 2),
            head_commit: "cb1feedface".into(),
            merge_commit: Some("cb1feedface".into()),
            ..merged_by_reachability(7, "profile", "auth")
        },
    );
    let vcs = at_plan().saying("cb1feedface", LandedCheck::Elsewhere);
    // Asked for "profile" alone would walk both; ask the walk to
    // reach it past a merged "auth".
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let prs_none = pr_state(vec![], false);
    let plan =
        plan_land(&snap, &prs_none, &forge_repo(), "profile", &forge, &vcs, &opts()).unwrap();
    let said: Vec<&str> = plan
        .warnings
        .iter()
        .map(String::as_str)
        .chain(plan.blockers.iter().map(|b| b.message.as_str()))
        .collect();
    assert!(
        said.iter().any(|m| m
            .contains("merged into \u{201c}auth\u{201d}, not \u{201c}main\u{201d}")),
        "{said:?}"
    );
    assert!(!said.iter().any(|m| m.contains("\u{201c}main\u{201d}, not \u{201c}main\u{201d}")));
    let _ = prs;
}

#[test]
fn an_enqueued_answer_to_a_stacked_merge_is_not_a_merge() {
    // GitHub answers "enqueued" for a pull request that already sits
    // in a merge queue, whatever was asked (its documentation; the
    // sandbox has no queue to try it on).
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    forge.answers_enqueued = true;
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert_eq!(outcome.steps[0].status, SubmitStepStatus::Failed);
    let story = outcome.steps[0].detail.as_deref().unwrap();
    assert!(story.contains("merge queue") && story.contains("has not merged yet"), "{story}");
    // No fetch, no check, no cleanup on a merge that did not happen.
    assert!(vcs.calls.borrow().is_empty(), "{:?}", vcs.calls);
    assert!(outcome.steps[1..]
        .iter()
        .all(|s| s.status == SubmitStepStatus::Skipped));
}

#[test]
fn a_github_stack_that_lands_elsewhere_is_not_merged_from_here() {
    // The stack's bottom pull request merges into "production"; #1
    // sits above it and its own base reads "main". A merge of #1
    // would take the pull request below along, into "production".
    let elsewhere = || {
        Some(StackSeat {
            number: 90,
            position: 2,
            size: 3,
            base: "production".into(),
        })
    };
    let snap = stacked_snapshot();
    let mut forge = StubLandForge::default();
    forge
        .states
        .insert(1, PrLandState { stack: elsewhere(), ..ready_state() });
    let prs = pr_state(
        vec![PrSummary { stack: elsewhere(), ..open_pr(1, "auth", "main") }],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(
        plan.blockers.iter().any(|b| !b.wait
            && b.message.contains("GitHub stack 90, which lands on \u{201c}production\u{201d}")),
        "{:?}",
        plan.blockers
    );

    // Planned while the stack landed on main, moved under it since:
    // the merge is refused at the last look.
    let mut forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    forge.states.get_mut(&7).unwrap().stack = Some(StackSeat {
        base: "production".into(),
        ..seat(2, 2).unwrap()
    });
    forge.calls.borrow_mut().clear();
    let outcome = execute_land(&plan, &StubVcs::new(post_fetch_snapshot()), &forge).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("the GitHub stack around #7 changed"));
    assert!(!forge.calls.borrow().iter().any(|c| c.starts_with("merge")));

    // The same for a stacked pull request that lands alone, where
    // there is no second look to catch it.
    let mut forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "auth", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(
        matches!(&plan.actions[0], LandAction::MergePr { number: 1, with, stack: Some(90), .. } if with.is_empty()),
        "{:?}",
        plan.actions[0]
    );
    forge.states.get_mut(&1).unwrap().stack = Some(StackSeat {
        base: "production".into(),
        ..seat(1, 2).unwrap()
    });
    forge.calls.borrow_mut().clear();
    let outcome = execute_land(&plan, &StubVcs::new(post_fetch_snapshot()), &forge).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("the GitHub stack around #1 changed"));
    assert!(!forge.calls.borrow().iter().any(|c| c.starts_with("merge")));
}

/// main(m) ── a1 (auth) ── b1 (bare, pushed, no pull request) ── c1
/// (cloud, @): three segments, the middle one without a pull request.
fn gapped_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("c1", "cloud: sync", NodeKind::WorkingCopy, &["b1"], &["cloud"]),
            node("b1", "bare: no pull request", NodeKind::Mutable, &["a1"], &["bare"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &["auth"]),
            node("m", "release", NodeKind::Immutable, &[], &["main"]),
        ],
        vec![
            bookmark("main", "m", SyncState::Synced, true),
            bookmark("auth", "a1", SyncState::Synced, false),
            bookmark("bare", "b1", SyncState::Synced, false),
            bookmark("cloud", "c1", SyncState::Synced, false),
        ],
    )
}

#[test]
fn the_hand_off_after_a_merge_goes_to_the_segment_directly_above_only() {
    // #9 targets "bare", which has no pull request. Pointed at main
    // and armed for auto-merge, #9 would show and land bare's commits
    // with nobody having opened a pull request for them.
    let snap = gapped_snapshot();
    let prs = pr_state(
        vec![
            PrSummary { head_commit: "ca1feedface".into(), ..open_pr(1, "auth", "main") },
            PrSummary { head_commit: "cc1feedface".into(), ..open_pr(9, "cloud", "bare") },
        ],
        false,
    );
    let mut forge = StubLandForge::default();
    forge
        .states
        .insert(1, PrLandState { head_commit: "ca1feedface".into(), ..ready_state() });
    forge.states.insert(
        9,
        PrLandState {
            base_branch: "bare".into(),
            head_commit: "cc1feedface".into(),
            ..ready_state()
        },
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "cloud", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert!(matches!(plan.actions[0], LandAction::MergePr { number: 1, .. }));
    assert!(
        !plan.actions.iter().any(|a| matches!(
            a,
            LandAction::RetargetPr { .. } | LandAction::EnableAutoMerge { .. }
        )),
        "{:?}",
        plan.actions
    );
    // The rest of the stack is still rebased and pushed.
    assert!(plan.actions.contains(&LandAction::PushStack {
        bookmarks: vec!["bare".into(), "cloud".into()]
    }));

    // The same when #1 merged before the run.
    let mut merged = StubLandForge::default();
    merged.merged.insert("auth".into(), merged_pr(1, "auth"));
    merged.states.insert(
        9,
        PrLandState {
            base_branch: "bare".into(),
            head_commit: "cc1feedface".into(),
            ..ready_state()
        },
    );
    let prs = pr_state(
        vec![PrSummary { head_commit: "cc1feedface".into(), ..open_pr(9, "cloud", "bare") }],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "cloud", &merged, &at_plan(), &opts()).unwrap();
    assert!(
        !plan.actions.iter().any(|a| matches!(
            a,
            LandAction::RetargetPr { .. } | LandAction::EnableAutoMerge { .. }
        )),
        "{:?}",
        plan.actions
    );
}

#[test]
fn automation_is_not_handed_a_pull_request_that_points_somewhere_else() {
    // Waiting on checks: the plan arms auto-merge on #1.
    let snap = stacked_snapshot();
    let prs = pr_state(vec![open_pr(1, "auth", "main")], false);
    let waiting = PrLandState {
        checks: ChecksRollup::Pending,
        merge_state: MergeStateStatus::Blocked,
        ..ready_state()
    };
    let mut forge = StubLandForge::default();
    forge.states.insert(1, waiting.clone());
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(matches!(plan.actions[0], LandAction::EnableAutoMerge { number: 1, .. }));
    // Retargeted to "release" after the plan, head unchanged.
    forge
        .states
        .insert(1, PrLandState { base_branch: "release".into(), ..waiting });
    forge.calls.borrow_mut().clear();
    let outcome = execute_land(&plan, &StubVcs::new(post_fetch_snapshot()), &forge).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("#1 now targets \u{201c}release\u{201d}, not \u{201c}main\u{201d}"));
    assert!(forge.automation_calls.borrow().is_empty());

    // The same for the merge queue.
    let queued = PrLandState {
        queue_on_base: true,
        queue_method: Some(MergeMethod::Squash),
        ..ready_state()
    };
    let mut forge = StubLandForge::default();
    forge.states.insert(1, queued.clone());
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(matches!(plan.actions[0], LandAction::EnqueuePr { number: 1, .. }));
    forge
        .states
        .insert(1, PrLandState { base_branch: "release".into(), ..queued });
    let outcome = execute_land(&plan, &StubVcs::new(post_fetch_snapshot()), &forge).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("#1 now targets \u{201c}release\u{201d}"));
    assert!(forge.enqueue_calls.borrow().is_empty());
}

#[test]
fn a_merged_pull_request_is_judged_with_the_head_it_was_merged_from() {
    // "auth" had a pull request, #1, merged from commit 0ddba11 long
    // ago (and reverted since). The work under "auth" now is other
    // commits. The repository is told which head #1 had, and answers
    // by trunk's tip: these changes are not there.
    let snap = land_snapshot();
    let prs = pr_state(vec![], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert(
        "auth".into(),
        PrSummary { head_commit: "0ddba11f00d".into(), ..merged_pr(1, "auth") },
    );
    let vcs = at_plan().saying(
        "landed1",
        LandedCheck::Missing { paths: vec!["flag.rs".into()], more: 0 },
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &vcs, &opts()).unwrap();
    assert_eq!(vcs.heads.borrow().as_slice(), ["0ddba11f00d"]);
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(
        plan.blockers[0].message.contains(
            "it was merged from another commit than \u{201c}auth\u{201d} has here"
        ) && plan.blockers[0].message.contains("(flag.rs)"),
        "{}",
        plan.blockers[0].message
    );

    // At the check after a merge, the head GitHub reports for the
    // merged pull request is the one passed on. One that is not the
    // commit here (a push landed with it: GitHub's lease in a stack
    // covers only the pull request asked for) is said, even when
    // trunk holds everything.
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    forge.merged.insert(
        "auth".into(),
        PrSummary { head_commit: "0ddba11f00d".into(), ..merged_pr(1, "auth") },
    );
    let vcs = StubVcs::new(post_fetch_snapshot()).saying("landed1", LandedCheck::Held);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(vcs.heads.borrow().as_slice(), ["0ddba11f00d"]);
    let story = outcome
        .steps
        .iter()
        .find(|s| matches!(s.action, LandAction::CheckLanded { .. }))
        .and_then(|s| s.detail.as_deref())
        .unwrap();
    assert!(
        story.contains("#1 was merged from 0ddba11f, not from ca2 as it is here"),
        "{story}"
    );
}

/// After a merge-commit landing of "auth" and a fetch: trunk's merge
/// commit has "auth"'s own commits as ancestors, so they are
/// immutable, and "profile" still sits on them.
fn merge_landed_snapshot() -> RepoSnapshot {
    snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a2"], &["profile"]),
            node("mm", "Merge pull request #1", NodeKind::Immutable, &["m", "a2"], &["main"]),
            node("a2", "auth: sessions", NodeKind::Immutable, &["a1"], &["auth"]),
            node("a1", "auth: login flow", NodeKind::Immutable, &["m"], &[]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "mm", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
        ],
    )
}

/// The same repository once "profile" has been rebased onto trunk:
/// "auth"'s commits are no longer drawn, though its bookmark is there.
fn undrawn_after() -> RepoSnapshot {
    snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["mm"], &["profile"]),
            node("mm", "Merge pull request #1", NodeKind::Immutable, &["m", "a2"], &["main"]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "mm", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
        ],
    )
}

#[test]
fn a_landed_bookmark_left_on_trunk_history_is_still_reconciled() {
    // A merge commit landed "auth" and a fetch brought it, but the
    // run stopped before it cleaned up (interrupted, or a later step
    // failed). The walk from "profile" ends at "auth"'s commits,
    // which are trunk now. The bookmark on them is what is left of
    // the segment: it is checked, cleaned up, and "profile" moves on.
    let snap = merge_landed_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(
        7,
        PrLandState {
            base_branch: "auth".into(),
            head_commit: "cb1feedface".into(),
            auto_merge_allowed: false,
            ..ready_state()
        },
    );
    let prs = pr_state(
        vec![PrSummary { head_commit: "cb1feedface".into(), ..open_pr(7, "profile", "auth") }],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.segments[0].status,
        LandSegmentStatus::Merged { number: 1, url: "https://github.com/o/r/pull/1".into() }
    );
    assert_eq!(
        plan.actions,
        vec![
            LandAction::FetchRemote { remote: "origin".into() },
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca2".into(),
                top_commit: "ca2".into(),
            },
            LandAction::RetargetPr {
                number: 7,
                bookmark: "profile".into(),
                to_base: "main".into(),
            },
            // Trunk's own merge commit sits on a2 as well; only the
            // mutable child is rebased.
            LandAction::RebaseOntoTrunk {
                root_change: "b1".into(),
                moves: 1,
                off: vec!["ca2".into()],
            },
            LandAction::PushStack { bookmarks: vec!["profile".into()] },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2".into(),
            },
            LandAction::AbandonLanded {
                bookmark: "auth".into(),
                change_ids: vec!["a2".into()],
                commits: vec!["ca2".into()],
            },
        ]
    );
    let vcs = StubVcs::new(merge_landed_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    // Nothing immutable was abandoned; the bookmark went.
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        ["fetch:origin", "rebase:b1", "push:profile:origin", "delete:auth", "push:auth:origin"]
    );

    // When the merge that took "auth" in dropped its content, there
    // is nothing to rebase and publish again: the commits are trunk's
    // already. The plan says what happened, in the words the by-name
    // plan uses, and leaves the bookmark.
    let dropped = at_plan().saying(
        "landed1",
        LandedCheck::Missing { paths: vec!["a.txt".into()], more: 0 },
    );
    let blocked =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &dropped, &opts()).unwrap();
    assert!(blocked.actions.is_empty(), "{:?}", blocked.actions);
    assert!(
        blocked.blockers.iter().any(|b| {
            b.message.contains("the merge that brought them in did not keep their changes (a.txt)")
                && b.message.contains("\u{201c}auth\u{201d} was left alone")
                && !b.message.contains("rebase onto the fetched")
        }),
        "{:?}",
        blocked.blockers
    );

    // Seen on the sandbox (W3): once "profile" has left them, the
    // snapshot no longer draws "auth"'s commits at all, so the run
    // cannot read where the bookmark points. The backend can, and
    // the bookmark still goes.
    let undrawn = undrawn_after();
    let vcs = StubVcs::new(undrawn.clone()).knowing("a2", "ca2");
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        ["fetch:origin", "push:profile:origin", "delete:auth", "push:auth:origin"]
    );
    // Moved in the meantime, to a commit the snapshot does not draw
    // either: the backend refuses, and nothing is deleted anywhere.
    let vcs = StubVcs::new(undrawn).knowing("a2", "0ddba11");
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert!(!vcs.calls.borrow().iter().any(|c| c.starts_with("delete")));
    assert!(!vcs.calls.borrow().contains(&"push:auth:origin".to_owned()));

    // A stack whose bottom pull request already points at trunk has no
    // business with the leftover under it: it lands as usual, and the
    // bookmark waits to be asked for by name.
    let retargeted = pr_state(
        vec![PrSummary { head_commit: "cb1feedface".into(), ..open_pr(7, "profile", "main") }],
        false,
    );
    let mut ready = StubLandForge::default();
    ready.merged.insert("auth".into(), merged_pr(1, "auth"));
    ready
        .states
        .insert(7, PrLandState { head_commit: "cb1feedface".into(), ..ready_state() });
    let plan =
        plan_land(&snap, &retargeted, &forge_repo(), "profile", &ready, &at_plan(), &opts())
            .unwrap();
    assert_eq!(plan.segments.len(), 1);
    assert!(matches!(plan.actions[0], LandAction::MergePr { number: 7, .. }));
    assert!(!ready.calls.borrow().contains(&"find_merged:auth".to_owned()));

    // Asked for by name, the bookmark is a plan of its own: nothing
    // to walk, so it goes by the commit #1 was merged from.
    let alone = pr_state(vec![], false);
    let plan =
        plan_land(&snap, &alone, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(matches!(plan.segments[0].status, LandSegmentStatus::Merged { number: 1, .. }));
    assert_eq!(
        plan.actions,
        vec![
            LandAction::FetchRemote { remote: "origin".into() },
            LandAction::CheckLanded {
                number: 1,
                bookmark: "auth".into(),
                bottom_commit: "ca2feedface".into(),
                top_commit: "ca2feedface".into(),
            },
            LandAction::CleanupBookmark {
                bookmark: "auth".into(),
                commit: "ca2feedface".into(),
            },
        ]
    );
    let vcs = StubVcs::new(merge_landed_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        ["fetch:origin", "delete:auth", "push:auth:origin"]
    );
    // With #7 still based on "auth", the by-name plan does nothing:
    // that is the stack's Land to do, with #7 moved first.
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(
        plan.blockers[0].message.contains("#7 is still based on it"),
        "{:?}",
        plan.blockers
    );
    // Not drawn at all (W3, once "profile" had left it): the snapshot
    // still says the bookmark is inside trunk.
    let mut bare = undrawn_after();
    bare.bookmarks[1].is_merged = true;
    let plan =
        plan_land(&bare, &alone, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan
        .actions
        .iter()
        .any(|a| matches!(a, LandAction::CleanupBookmark { .. })));

    // A bookmark on trunk history is not a stack when no merged pull
    // request was made from its commit, or when the repository does
    // not find that commit in trunk. As before.
    let mut unrelated = StubLandForge::default();
    unrelated.merged.insert(
        "auth".into(),
        PrSummary { head_commit: "0ddba11f00d".into(), ..merged_pr(1, "auth") },
    );
    // In trunk's history and dropped by the merge that brought it in:
    // said plainly, and nothing is planned.
    let dropped = at_plan().saying(
        "landed1",
        LandedCheck::Missing { paths: vec!["flag.txt".into()], more: 0 },
    );
    let plan =
        plan_land(&snap, &alone, &forge_repo(), "auth", &forge, &dropped, &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(
        plan.blockers[0]
            .message
            .contains("the merge that brought them in did not keep their changes (flag.txt)"),
        "{:?}",
        plan.blockers
    );

    let elsewhere = at_plan().saying("landed1", LandedCheck::Elsewhere);
    for (forge, vcs) in [
        (&unrelated, &at_plan()),
        (&StubLandForge::default(), &at_plan()),
        (&forge, &elsewhere),
    ] {
        let err = plan_land(&snap, &alone, &forge_repo(), "auth", forge, vcs, &opts())
            .unwrap_err();
        assert!(err.to_string().contains("points at immutable history"), "{err}");
    }
}

#[test]
fn landed_segments_are_swept_from_the_top_down() {
    // Seen on the sandbox (W1b): three pull requests landed in one
    // request. Abandoning the bottom segment first made jj rewrite
    // the two above it, which then no longer were the commits the
    // plan named, and they were left behind.
    let snap = stacked_snapshot();
    let forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    // After the fetch everything planned is still here, on the old
    // trunk commit, next to the new trunk.
    let post = snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["a2"], &["profile"]),
            node("a2", "auth: sessions", NodeKind::Mutable, &["a1"], &["auth"]),
            node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
            node("s", "profile (squash)", NodeKind::Immutable, &["m"], &["main"]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "s", SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Synced, false),
        ],
    );
    let vcs = StubVcs::new(post);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let abandons: Vec<String> = vcs
        .calls
        .borrow()
        .iter()
        .filter(|c| c.starts_with("abandon"))
        .cloned()
        .collect();
    assert_eq!(abandons, ["abandon:cb1", "abandon:ca2,ca1"]);
    assert!(
        !outcome
            .steps
            .iter()
            .any(|s| s.detail.as_deref().is_some_and(|d| d.contains("left in place"))),
        "{:?}",
        outcome.steps
    );
    // Nothing mutable is left of the stack.
    assert!(vcs
        .snapshot()
        .unwrap()
        .nodes
        .iter()
        .all(|n| n.kind == NodeKind::Immutable));
}

#[test]
fn a_branch_that_moved_on_github_is_a_blocker_a_fetch_can_clear() {
    let snap = land_snapshot();
    let prs = pr_state(vec![open_pr(1, "auth", "main")], false);
    let mut forge = StubLandForge::default();
    forge.states.insert(
        1,
        PrLandState {
            head_commit: "bd4aafaa792eafce7f2216938b97facbb08b1ecc".into(),
            ..ready_state()
        },
    );
    let plan = plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert_eq!(plan.blockers.len(), 1);
    // A person is told to fetch and look; an auto-land job reads the
    // flag (see the job's own test).
    assert!(plan.blockers[0].fetch && !plan.blockers[0].wait);
    // Older persisted blockers read as before.
    let old: LandBlocker =
        serde_json::from_value(json!({ "message": "x", "wait": true })).unwrap();
    assert!(!old.fetch);
}

// ---- Round 3: what the second reviews found ----

#[test]
fn a_change_with_a_conflict_is_not_merged_enqueued_or_armed() {
    // A jj conflict pushed with git: in sync, a ready pull request,
    // and a tree GitHub reads as ordinary files.
    let mut snap = land_snapshot();
    snap.nodes[2].has_conflict = true; // a1, under "auth"
    let prs = pr_state(vec![open_pr(1, "auth", "main")], false);
    for land in [
        ready_state(),
        PrLandState {
            checks: ChecksRollup::Pending,
            merge_state: MergeStateStatus::Blocked,
            ..ready_state()
        },
        PrLandState {
            queue_on_base: true,
            queue_method: Some(MergeMethod::Squash),
            ..ready_state()
        },
    ] {
        let mut forge = StubLandForge::default();
        forge.states.insert(1, land);
        let plan =
            plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
        assert!(plan.actions.is_empty(), "{:?}", plan.actions);
        assert!(
            plan.blockers.iter().any(|b| !b.wait
                && b.message.contains("a1 under \u{201c}auth\u{201d} has conflicts")),
            "{:?}",
            plan.blockers
        );
    }
    // Nor when someone else's branch holds the conflicted change: it
    // is immutable to jj then, and still what this pull request lands.
    let mut held = snap.clone();
    for node in held.nodes.iter_mut().filter(|n| n.id == "a1" || n.id == "a2") {
        node.kind = NodeKind::Immutable;
        node.held = true;
    }
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    let plan =
        plan_land(&held, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert!(
        plan.blockers
            .iter()
            .any(|b| b.message.contains("a1 under \u{201c}auth\u{201d} has conflicts")),
        "{:?}",
        plan.blockers
    );

    // In a GitHub stack a conflicted segment does not ride along.
    let mut snap = stacked_snapshot();
    snap.nodes[0].has_conflict = true; // b1, under "profile"
    let forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(
        matches!(&plan.actions[0], LandAction::MergePr { number: 1, with, .. } if with.is_empty()),
        "{:?}",
        plan.actions[0]
    );

    // And the next pull request up is not armed for auto-merge.
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(7, PrLandState { base_branch: "auth".into(), ..ready_state() });
    let mut snap = land_snapshot();
    snap.bookmarks[2].sync = SyncState::Synced;
    snap.nodes[0].has_conflict = true;
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), open_pr(7, "profile", "auth")],
        false,
    );
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(matches!(plan.actions[0], LandAction::MergePr { number: 1, .. }));
    assert!(!plan
        .actions
        .iter()
        .any(|a| matches!(a, LandAction::EnableAutoMerge { .. })));
}

#[test]
fn the_pull_request_asked_for_is_looked_at_once_more_before_a_stacked_merge() {
    // The stack is dissolved after the run's first look at #7 and
    // before the request. #7's head and base have not changed, so
    // GitHub's lease would pass, and the merge would go into "auth".
    let snap = stacked_snapshot();
    let mut forge = stacked_forge();
    let plan =
        plan_land(&snap, &stacked_prs(), &forge_repo(), "profile", &forge, &at_plan(), &opts())
            .unwrap();
    assert!(matches!(&plan.actions[0], LandAction::MergePr { number: 7, with, .. } if with.len() == 1));
    forge.calls.borrow_mut().clear();
    forge.dissolved_after.insert(7, 1);
    let vcs = StubVcs::new(post_fetch_snapshot());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    assert!(outcome.steps[0]
        .detail
        .as_deref()
        .unwrap()
        .contains("the GitHub stack around #7 changed"));
    assert_eq!(
        forge.calls.borrow().as_slice(),
        ["land_state:7", "land_state:1", "land_state:7"],
        "three looks and no merge request"
    );
    assert!(vcs.calls.borrow().is_empty());
}

#[test]
fn a_change_started_on_a_landed_one_during_the_run_goes_onto_trunk() {
    // After the plan was made, a new change was started on "auth"'s
    // top change. Abandoning that change would rebase the new one
    // onto what was below "auth": trunk as it was before "auth"
    // landed. Its tree would lose what just landed.
    let snap = land_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let plan = plan_land(
        &snap,
        &pr_state(vec![], false),
        &forge_repo(),
        "auth",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    let mut post = post_fetch_snapshot();
    post.nodes[0].commit_id = "cb1".into();
    post.nodes.insert(
        0,
        node("n1", "started during the run", NodeKind::Mutable, &["a2"], &["later"]),
    );
    post.bookmarks.push(bookmark("later", "n1", SyncState::LocalOnly, false));
    let vcs = StubVcs::new(post);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert_eq!(
        vcs.calls.borrow().as_slice(),
        [
            "fetch:origin",
            "rebase:b1",
            "delete:auth",
            "push:auth:origin",
            "rebase:n1",
            "abandon:ca2,ca1"
        ]
    );
    // It was moved off exactly the commits being abandoned, onto the
    // remote's trunk.
    assert_eq!(
        vcs.rebased_off.borrow().last().map(String::as_str),
        Some("n1@origin off ca2,ca1")
    );
    let after = vcs.snapshot().unwrap();
    let late = after.nodes.iter().find(|n| n.id == "n1").unwrap();
    assert_eq!(late.parents, ["s"], "on trunk, not on what was below auth");
    assert_eq!(late.commit_id, "cn1", "and not rewritten by the abandon");
    let story = outcome.steps.last().unwrap().detail.as_deref().unwrap();
    assert!(story.contains("n1 sat on them and went onto \u{201c}main\u{201d} first"), "{story}");

    // The same when someone else's branch already sits on the new
    // change: immutable to jj, and still the user's to carry along.
    let mut post = post_fetch_snapshot();
    post.nodes[0].commit_id = "cb1".into();
    // Everything under their branch is held: the landed changes too.
    for node in post.nodes.iter_mut().filter(|n| n.id == "a1" || n.id == "a2") {
        node.kind = NodeKind::Immutable;
        node.held = true;
    }
    let mut late = node("n1", "started during the run", NodeKind::Immutable, &["a2"], &["later"]);
    late.held = true;
    post.nodes.insert(0, late);
    post.bookmarks.push(bookmark("later", "n1", SyncState::Synced, false));
    let vcs = StubVcs::new(post);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let calls = vcs.calls.borrow();
    let at = |what: &str| calls.iter().position(|c| c == what);
    assert!(at("rebase:n1").is_some() && at("rebase:n1") < at("abandon:ca2,ca1"), "{calls:?}");
}

#[test]
fn a_chain_that_merges_a_side_branch_in_names_only_the_landed_parent() {
    // b1 merges a side branch: its parents are a2 (landed) and x1.
    let mut snap = land_snapshot();
    snap.nodes[0].parents = vec!["a2".into(), "x1".into()];
    snap.nodes.insert(
        1,
        node("x1", "side: more", NodeKind::Mutable, &["m"], &[]),
    );
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let plan = plan_land(
        &snap,
        &pr_state(vec![], false),
        &forge_repo(),
        "auth",
        &forge,
        &at_plan(),
        &opts(),
    )
    .unwrap();
    assert!(plan.actions.contains(&LandAction::RebaseOntoTrunk {
        root_change: "b1".into(),
        moves: 1,
        off: vec!["ca2".into()],
    }));
    let mut post = post_fetch_snapshot();
    post.nodes[0].commit_id = "cb1".into();
    let vcs = StubVcs::new(post);
    execute_land(&plan, &vcs, &forge).unwrap();
    // The backend is told which parent landed and which remote's
    // trunk takes its place; it keeps the other parent.
    assert_eq!(vcs.rebased_off.borrow().as_slice(), ["b1@origin off ca2"]);
    assert!(vcs.remotes.borrow().iter().all(|r| r == "origin"));
    assert!(!vcs.remotes.borrow().is_empty());
}

#[test]
fn a_branch_other_pull_requests_are_based_on_is_not_taken_for_a_leftover() {
    // "auth" stands for a long-lived branch here: merged into trunk
    // with a merge commit, unmoved since, and a teammate's #50 is
    // based on it besides #7.
    let snap = merge_landed_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    forge.states.insert(
        7,
        PrLandState {
            base_branch: "auth".into(),
            head_commit: "cb1feedface".into(),
            ..ready_state()
        },
    );
    let mine = PrSummary { head_commit: "cb1feedface".into(), ..open_pr(7, "profile", "auth") };
    let theirs = open_pr(50, "teammate", "auth");
    let prs = pr_state(vec![mine.clone(), theirs.clone()], false);

    // Landing the stack above it does nothing about the branch. The
    // plan says what it said before: #7 targets a branch that is not
    // trunk.
    let plan =
        plan_land(&snap, &prs, &forge_repo(), "profile", &forge, &at_plan(), &opts()).unwrap();
    assert!(plan.actions.is_empty(), "{:?}", plan.actions);
    assert_eq!(plan.segments.len(), 1);
    assert!(
        plan.blockers[0].message.contains("#7 still targets \u{201c}auth\u{201d}"),
        "{:?}",
        plan.blockers
    );

    let partial = pr_state(vec![], true);
    assert!(plan_land(
        &snap,
        &partial,
        &forge_repo(),
        "auth",
        &forge,
        &at_plan(),
        &opts()
    )
    .is_err());

    // Asked for by name, it is not deleted, and nothing is retargeted.
    for (prs, wanted) in [
        (pr_state(vec![theirs.clone()], false), "#50 is still based on it"),
        (prs, "#7 and #50 are still based on it"),
    ] {
        let plan =
            plan_land(&snap, &prs, &forge_repo(), "auth", &forge, &at_plan(), &opts()).unwrap();
        assert!(plan.actions.is_empty(), "{:?}", plan.actions);
        assert_eq!(plan.blockers.len(), 1);
        assert!(
            !plan.blockers[0].wait && plan.blockers[0].message.contains(wanted),
            "{:?}",
            plan.blockers
        );
        assert!(execute_land(&plan, &StubVcs::new(merge_landed_snapshot()), &forge).is_err());
    }
}

#[test]
fn a_bookmark_the_fetch_moved_to_the_merged_head_is_said_to_be_that() {
    // "Update branch" on GitHub added a commit to #1's branch, and #1
    // was then merged there. The plan is made from the commit that is
    // here; the run's fetch moves the bookmark to the merged head.
    let snap = land_snapshot();
    let mut forge = StubLandForge::default();
    forge.merged.insert(
        "auth".into(),
        PrSummary { head_commit: "c0ffee11".into(), ..merged_pr(1, "auth") },
    );
    let plan = plan_land(
        &snap,
        &pr_state(vec![], false),
        &forge_repo(),
        "auth",
        &forge,
        &at_plan().saying("landed1", LandedCheck::Held),
        &opts(),
    )
    .unwrap();
    let mut post = post_fetch_snapshot();
    post.nodes[0].commit_id = "cb1".into();
    post.nodes.insert(
        0,
        GraphNode {
            commit_id: "c0ffee11".into(),
            ..node("u1", "Merge main into auth", NodeKind::Mutable, &["a2", "s"], &["auth"])
        },
    );
    post.bookmarks[1].target = "u1".into();
    let vcs = StubVcs::new(post).saying("landed1", LandedCheck::Held);
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    let story = outcome
        .steps
        .iter()
        .find(|s| matches!(s.action, LandAction::CleanupBookmark { .. }))
        .and_then(|s| s.detail.as_deref())
        .unwrap();
    assert!(
        story.contains("moved to c0ffee11 with the fetch: the commit #1 was merged from")
            && story.contains("land again to clean it up"),
        "{story}"
    );
    assert!(!vcs.calls.borrow().iter().any(|c| c.starts_with("delete")));
}

#[test]
fn stacked_fields_parse_from_both_queries() {
    let data = json!({
        "repository": {
            "autoMergeAllowed": false,
            "mergeQueue": null,
            "pullRequest": {
                "id": "PR_node3",
                "state": "MERGED",
                "isDraft": false,
                "mergeable": "UNKNOWN",
                "baseRefName": "b1-two",
                "headRefOid": "b71a5797",
                "mergeCommit": { "oid": "665c293e" },
                "stack": { "number": 15, "size": 3, "baseRefName": "main" },
                "stackEntry": { "position": 3 },
                "commits": { "nodes": [] }
            }
        }
    });
    let state = parse_pr_land_state(&data, 14).unwrap();
    assert_eq!(state.merge_commit.as_deref(), Some("665c293e"));
    assert_eq!(
        state.stack,
        Some(StackSeat { number: 15, position: 3, size: 3, base: "main".into() })
    );
    // Its own base ref still names the branch below; it landed on the
    // stack's base.
    assert_eq!(state.base_branch, "b1-two");
    assert_eq!(state.landing_branch(), "main");
}

/// main(m) ── a1 ── a2 (auth) ── t1 (their-top, @): #9 by kim sat on
/// the stack and was taken over, so its branch is a bookmark here.
/// `trunk` is where main stands: "m" before the landing, "s" after
/// the squash of auth was fetched.
fn taken_over_snapshot(trunk: &str) -> RepoSnapshot {
    let mut nodes = vec![
        node("t1", "their fix", NodeKind::WorkingCopy, &["a2"], &["their-top"]),
        node("a2", "auth: sessions", NodeKind::Mutable, &["a1"], &["auth"]),
        node("a1", "auth: login flow", NodeKind::Mutable, &["m"], &[]),
    ];
    if trunk == "s" {
        nodes.push(node("s", "auth (squash)", NodeKind::Immutable, &["m"], &["main"]));
        nodes.push(node("m", "release", NodeKind::Immutable, &[], &[]));
    } else {
        nodes.push(node("m", "release", NodeKind::Immutable, &[], &["main"]));
    }
    let mut snap = snapshot(
        nodes,
        vec![
            bookmark("main", trunk, SyncState::Synced, true),
            bookmark("auth", "a2", SyncState::Synced, false),
            bookmark("their-top", "t1", SyncState::Synced, false),
        ],
    );
    snap.taken_over = vec![jiji_core::snapshot::TakenOver {
        bookmark: "their-top".into(),
        remote: "origin".into(),
        number: 9,
        author: Some("kim".into()),
    }];
    snap
}

fn taken_over_github() -> (RepoPrState, StubLandForge) {
    let prs = pr_state(
        vec![open_pr(1, "auth", "main"), their_pr(9, "their-top", "auth", "kim", "ct1")],
        false,
    );
    let mut forge = StubLandForge::default();
    forge.states.insert(1, ready_state());
    forge.states.insert(
        9,
        PrLandState {
            base_branch: "auth".into(),
            head_commit: "ct1".into(),
            ..ready_state()
        },
    );
    *forge.open_by_base.borrow_mut() = prs.report.prs.clone();
    (prs, forge)
}

fn steps_of(plan: &LandPlan) -> Vec<String> {
    plan.actions
        .iter()
        .map(|action| match action {
            LandAction::MergePr { number, .. } => format!("merge #{number}"),
            LandAction::FetchRemote { .. } => "fetch".into(),
            LandAction::CheckLanded { number, .. } => format!("check #{number}"),
            LandAction::RetargetPr { number, to_base, .. } => {
                format!("retarget #{number} -> {to_base}")
            }
            LandAction::RetargetOther { number, .. } => format!("retarget other #{number}"),
            LandAction::RebaseOntoTrunk { root_change, .. } => format!("rebase {root_change}"),
            LandAction::PushStack { bookmarks } => format!("push {}", bookmarks.join(",")),
            LandAction::CleanupBookmark { bookmark, .. } => format!("clean up {bookmark}"),
            LandAction::AbandonLanded { bookmark, .. } => format!("abandon {bookmark}"),
            LandAction::EnableAutoMerge { number, .. } => format!("auto-merge #{number}"),
            other => format!("{other:?}"),
        })
        .collect()
}

/// Taken over, their pull request is a segment of the landing like
/// any of the user's own: retargeted, rebased and pushed with the
/// stack when the one below it lands, and merged in its turn. The
/// plan says whose it is, and nothing treats it as someone else's.
#[test]
fn a_taken_over_pull_request_lands_with_the_stack() {
    let snap = taken_over_snapshot("m");
    let (prs, forge) = taken_over_github();
    let at_plan = StubVcs::new(snap.clone());
    let plan = plan_land(&snap, &prs, &forge_repo(), "their-top", &forge, &at_plan, &opts()).unwrap();
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.segments.iter().map(|s| s.bookmark.as_str()).collect::<Vec<_>>(),
        ["auth", "their-top"]
    );
    assert_eq!(
        steps_of(&plan),
        [
            "merge #1",
            "fetch",
            "check #1",
            "retarget #9 -> main",
            "rebase t1",
            "push their-top",
            "clean up auth",
            "abandon auth",
            "auto-merge #9",
        ]
    );
    assert_eq!(
        plan.warnings
            .iter()
            .filter(|w| w.contains("taken over") || w.contains("someone else"))
            .collect::<Vec<_>>(),
        ["#9 by @kim was taken over, and lands with this stack like a pull request of your \
          own: Land rebases and pushes its branch with the stack, merges it, and removes its \
          branch once it has landed"]
    );

    // Run: their branch is pushed with the stack, from here.
    let vcs = StubVcs::new(taken_over_snapshot("s"));
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(!outcome.failed, "{:?}", outcome.steps);
    assert!(
        vcs.calls.borrow().contains(&"push:their-top:origin".to_owned()),
        "{:?}",
        vcs.calls
    );

    // A newer pull request from the same branch does not take its
    // place: what lands is the one the branch was taken over for.
    let mut open = prs.report.prs.clone();
    open.insert(0, their_pr(12, "their-top", "main", "kim", "ct1"));
    let with_newer = pr_state(open, false);
    assert_eq!(with_newer.by_branch["their-top"].number, 12);
    let plan = plan_land(&snap, &with_newer, &forge_repo(), "their-top", &forge, &at_plan, &opts()).unwrap();
    assert_eq!(steps_of(&plan).last().map(String::as_str), Some("auto-merge #9"));
    assert!(
        plan.warnings.iter().any(|w| w.starts_with("#9 by @kim was taken over")),
        "{:?}",
        plan.warnings
    );

    // A record of a branch that was taken over from another remote
    // says nothing about this remote's pull requests: the newest is
    // the branch's here, and nothing calls it taken over.
    let mut elsewhere = taken_over_snapshot("m");
    elsewhere.taken_over[0].remote = "upstream".into();
    let landing = |prs: &RepoPrState| {
        plan_land(
            &elsewhere,
            prs,
            &forge_repo(),
            "their-top",
            &forge,
            &StubVcs::new(elsewhere.clone()),
            &opts(),
        )
        .unwrap()
    };
    for prs in [&with_newer, &prs] {
        let plan = landing(prs);
        assert!(
            !plan.warnings.iter().any(|w| w.contains("was taken over")),
            "{:?}",
            plan.warnings
        );
    }
    let theirs = landing(&with_newer).segments.last().unwrap().pr.clone();
    assert_eq!(theirs.map(|pr| pr.number), Some(12));

    // Without the record the same bookmark is the user's own, and the
    // plan has nothing to say about it.
    let mut own = taken_over_snapshot("m");
    own.taken_over.clear();
    let plan = plan_land(&own, &prs, &forge_repo(), "their-top", &forge, &StubVcs::new(own.clone()), &opts())
        .unwrap();
    assert!(
        !plan.warnings.iter().any(|w| w.contains("taken over")),
        "{:?}",
        plan.warnings
    );
}

/// A change that is here twice does not land in either form: what
/// would merge is the copy the stack happens to hold. That is the
/// state a stale branch of theirs leaves when it is made a bookmark
/// as it is, and Land refuses it as Publish does, whatever way led
/// there. Copies that are only what someone else's branch still has
/// are not the user's to resolve, and do not stop a landing.
#[test]
fn a_landing_through_a_divergent_change_is_refused() {
    let (prs, forge) = taken_over_github();
    let blockers = |snap: &RepoSnapshot| -> Vec<String> {
        plan_land(snap, &prs, &forge_repo(), "their-top", &forge, &StubVcs::new(snap.clone()), &opts())
            .unwrap()
            .blockers
            .into_iter()
            .map(|blocker| blocker.message)
            .collect()
    };
    let mut snap = taken_over_snapshot("m");
    assert!(blockers(&snap).is_empty());
    snap.nodes[0].is_divergent = true;
    assert_eq!(
        blockers(&snap),
        ["t1 under \u{201c}their-top\u{201d} is divergent: that change is here twice, and a \
          landing would merge the copy this stack holds, which may be the earlier one. \
          Resolve the divergence first"]
    );
    // In any segment of the stack, the one that lands first included.
    snap.nodes[0].is_divergent = false;
    snap.nodes[2].is_divergent = true;
    assert_eq!(blockers(&snap).len(), 1, "{:?}", blockers(&snap));
    assert!(blockers(&snap)[0].starts_with("a1 under \u{201c}auth\u{201d} is divergent"));
    // The other copies are only on someone else's branch.
    snap.nodes[2].old_copies_held = true;
    assert!(blockers(&snap).is_empty(), "{:?}", blockers(&snap));

    // A taken-over branch that reads as conflicted was pushed to
    // again: the refusal says where the other copy most likely is
    // from.
    snap.nodes[2].old_copies_held = false;
    snap.conflicts
        .push(jiji_core::snapshot::ConflictItem::bookmark(
            "their-top",
            vec![],
        ));
    assert!(
        blockers(&snap).iter().any(|b| b.ends_with(
            "Resolve the divergence first. The other copy may be an earlier one that came \
             back when \u{201c}their-top\u{201d} (#9 by @kim) was pushed to again: once that \
             branch is brought together, abandon what is left of it"
        )),
        "{:?}",
        blockers(&snap)
    );
}

/// A rebase merge keeps jj's change ids. Made outside this run (by
/// hand on GitHub, or by the auto-merge an earlier landing armed) and
/// fetched since, it leaves the copies here of what landed beside
/// trunk's: the same changes twice, so they read as divergent. They
/// are not about to land. They have, and the reconcile abandons them.
/// The refusal for a divergent change is about what a run would
/// merge or push, and passes over a segment that has landed. A
/// divergent change in the segment above is refused as ever.
#[test]
fn a_rebase_merge_from_outside_the_run_is_reconciled_though_its_copies_read_as_divergent() {
    let twice = |id: &str, change: &str, kind: NodeKind, parent: &str, bookmarks: &[&str]| {
        GraphNode {
            change_id: change.into(),
            commit_id: id.into(),
            is_divergent: true,
            ..node(id, "auth", kind, &[parent], bookmarks)
        }
    };
    // The snapshot after the merge and the fetch.
    let mut snap = snapshot(
        vec![
            node("b1", "profile: avatars", NodeKind::WorkingCopy, &["ca2"], &["profile"]),
            // Trunk's replayed commits, immutable, with the same ids.
            twice("f00d2", "a2", NodeKind::Immutable, "f00d1", &["main"]),
            twice("f00d1", "a1", NodeKind::Immutable, "m", &[]),
            // The copies here, mutable, answering to their commit ids.
            twice("ca2", "a2", NodeKind::Mutable, "ca1", &["auth"]),
            twice("ca1", "a1", NodeKind::Mutable, "m", &[]),
            node("m", "release", NodeKind::Immutable, &[], &[]),
        ],
        vec![
            bookmark("main", "f00d2", SyncState::Synced, true),
            bookmark("auth", "ca2", SyncState::Synced, false),
            bookmark("profile", "b1", SyncState::Ahead, false),
        ],
    );
    assert!(snap.nodes[3].diverged_here() && snap.nodes[4].diverged_here());
    let prs = pr_state(vec![open_pr(7, "profile", "auth")], false);
    let mut forge = StubLandForge::default();
    forge.merged.insert("auth".into(), merged_pr(1, "auth"));
    let planned = |snap: &RepoSnapshot| {
        plan_land(snap, &prs, &forge_repo(), "profile", &forge, &StubVcs::new(snap.clone()), &opts())
            .unwrap()
    };

    let plan = planned(&snap);
    assert!(plan.blockers.is_empty(), "{:?}", plan.blockers);
    assert_eq!(
        plan.segments[0].status,
        LandSegmentStatus::Merged { number: 1, url: "https://github.com/o/r/pull/1".into() }
    );
    // The whole reconcile, the abandoning of those very copies
    // included.
    assert_eq!(
        steps_of(&plan),
        [
            "fetch",
            "check #1",
            "retarget #7 -> main",
            "rebase b1",
            "push profile",
            "clean up auth",
            "abandon auth",
        ]
    );
    assert!(plan.actions.contains(&LandAction::AbandonLanded {
        bookmark: "auth".into(),
        change_ids: vec!["ca2".into(), "ca1".into()],
        commits: vec!["ca2".into(), "ca1".into()],
    }));

    // What is still to land is held to the rule: the segment above,
    // which this run would rebase and push.
    snap.nodes[0].is_divergent = true;
    let blockers: Vec<String> = planned(&snap).blockers.into_iter().map(|b| b.message).collect();
    assert_eq!(blockers.len(), 1, "{blockers:?}");
    assert!(
        blockers[0].starts_with("b1 under \u{201c}profile\u{201d} is divergent"),
        "{blockers:?}"
    );
}

/// The push of the rebased stack carries a lease like any push. When
/// the remote refuses it because the author of a taken-over branch
/// pushed in the meantime, the step says so and what to do.
#[test]
fn a_landing_whose_push_meets_a_new_commit_of_theirs_says_so() {
    let snap = taken_over_snapshot("m");
    let (prs, forge) = taken_over_github();
    let plan = plan_land(&snap, &prs, &forge_repo(), "their-top", &forge, &StubVcs::new(snap.clone()), &opts())
        .unwrap();
    let mut vcs = StubVcs::new(taken_over_snapshot("s"));
    vcs.refuses_deletion.push("their-top".into());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    assert!(outcome.failed);
    let push = outcome
        .steps
        .iter()
        .find(|step| matches!(step.action, LandAction::PushStack { .. }))
        .unwrap();
    assert_eq!(push.status, SubmitStepStatus::Failed);
    assert_eq!(
        push.detail.as_deref(),
        Some(
            "Could not apply the change: their-top moved on the remote since the last fetch; \
             fetch, reconcile, and push again. \u{201c}their-top\u{201d} is #9 by @kim's \
             branch, taken over: it was pushed to again since the last fetch, and nothing \
             there was overwritten. Fetch: the new commits arrive beside yours, and \
             \u{201c}their-top\u{201d} reads as conflicted until you have rebased their new \
             commits onto \u{201c}their-top\u{201d} as it is here and pointed it at the \
             result. Then publish, and land again"
        )
    );
    // The same refusal for a branch of the user's own reads as before.
    let mut own = taken_over_snapshot("s");
    own.taken_over.clear();
    let mut vcs = StubVcs::new(own);
    vcs.refuses_deletion.push("their-top".into());
    let outcome = execute_land(&plan, &vcs, &forge).unwrap();
    let push = outcome
        .steps
        .iter()
        .find(|step| matches!(step.action, LandAction::PushStack { .. }))
        .unwrap();
    assert_eq!(
        push.detail.as_deref(),
        Some(
            "Could not apply the change: their-top moved on the remote since the last fetch; \
             fetch, reconcile, and push again"
        )
    );
}

/// The two ways to spare someone else's pull request the landed
/// commits are named only where they are open: taking over for a
/// pull request of this repository, a GitHub stack for the one that
/// sits on top of the chain, and neither where nothing goes stale.
#[test]
fn the_ways_to_spare_their_pull_request_are_named_only_where_they_are_open() {
    let snap = land_snapshot();
    let note = |prs: &RepoPrState, options: &LandOptions| -> String {
        let mut forge = StubLandForge::default();
        their_states(&mut forge);
        *forge.open_by_base.borrow_mut() = prs.report.prs.clone();
        let plan =
            plan_land(&snap, prs, &forge_repo(), "profile", &forge, &at_plan(), options).unwrap();
        let mut notes = plan.warnings.into_iter().filter(|w| w.contains("someone else's"));
        let note = notes.next().expect("a note about someone else's pull requests");
        assert_eq!(notes.next(), None);
        note
    };
    let with = |change: &dyn Fn(&mut Vec<PrSummary>)| {
        let mut all = with_others().report.prs;
        change(&mut all);
        pr_state(all, false)
    };

    // Only the one on top: both ways are open for it.
    let top_only = with(&|all| all.retain(|pr| pr.number != 8));
    assert!(
        note(&top_only, &opts()).ends_with(
            "until its author rebases \u{201c}their-top\u{201d}. To spare its author that, \
             take it over first (take-over 9): it is then rebased and landed from here, like \
             a pull request of your own. Or link the chain as a GitHub stack before landing \
             (publish --stack takes #9 by @kim in, on top): GitHub then rebases its branch \
             itself after each merge below it"
        ),
        "{}",
        note(&top_only, &opts())
    );
    // Only the one in the middle: a stack is one line, and it is
    // beside it.
    let mid_only = with(&|all| all.retain(|pr| pr.number != 9));
    assert!(
        note(&mid_only, &opts()).ends_with(
            "until its author rebases \u{201c}their-mid\u{201d}. To spare its author that, \
             take it over first (take-over 8): it is then rebased and landed from here, like \
             a pull request of your own"
        ),
        "{}",
        note(&mid_only, &opts())
    );
    // The one on top is from a fork: neither way is open for it, and
    // the note says which one can be spared and why the other cannot.
    let fork_on_top = with(&|all| all[2].head_owner = Some("kim".into()));
    assert!(
        note(&fork_on_top, &opts()).ends_with(
            "until its author rebases \u{201c}their-top\u{201d}. #8 by @sam can be spared \
             that: take it over first (take-over 8): it is then rebased and landed from here, \
             like a pull request of your own. #9 by @kim is from a fork, whose branch is in \
             another repository: it cannot be taken over"
        ),
        "{}",
        note(&fork_on_top, &opts())
    );
    // A merge commit lands the branch under #8 with its own commits:
    // #8 goes on showing what it shows, and only #9, whose base this
    // run still rewrites, is offered a way out.
    let by_merge = LandOptions { method: Some(MergeMethod::Merge), ..opts() };
    let told = note(&with_others(), &by_merge);
    assert!(told.contains("take-over 9") && !told.contains("take-over 8"), "{told}");
}
