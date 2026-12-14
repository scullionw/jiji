//! The only simulated part is the hosting service. Read every open head
//! from the private bare remote. A merge writes a real squash commit so
//! the normal fetch, trunk verification and local reconciliation must work.
use super::git;
use jiji_forge::{
    github::{AsyncMerge, Restack},
    land::Mergeable,
    AutoLandPrs, ChecksRollup, ExistingComment, ForgeError, LandForge, MergeMethod,
    MergeStateStatus, PrLandState, PrState, PrStateReport, PrSummary, RepoPrState, ReviewDecision,
    StackCommentSource, SubmitForge,
};
use std::cell::RefCell;
use std::path::PathBuf;

type Result<T> = std::result::Result<T, ForgeError>;

fn read_error(error: impl std::fmt::Display) -> ForgeError {
    ForgeError::Plan(format!("Could not read the local Git remote. {error}"))
}

fn unsupported<T>() -> Result<T> {
    Err(ForgeError::Plan(
        "Metro only supports a dependent chain with direct squash merges.".into(),
    ))
}

struct Request {
    pr: PrSummary,
    comment: Option<ExistingComment>,
}

pub(super) struct Origin {
    dir: PathBuf,
    git: gix::Repository,
    requests: RefCell<Vec<Request>>,
}

impl Origin {
    pub fn new(dir: PathBuf) -> Result<Self> {
        git(&dir, &["symbolic-ref", "HEAD", "refs/heads/main"])?;
        Ok(Self {
            git: gix::open(&dir).map_err(read_error)?,
            dir,
            requests: RefCell::default(),
        })
    }

    pub fn head(&self, name: &str) -> Result<String> {
        let mut branch = self
            .git
            .find_reference(format!("refs/heads/{name}").as_str())
            .map_err(read_error)?;
        Ok(branch
            .peel_to_commit()
            .map_err(read_error)?
            .id()
            .to_string())
    }

    pub fn read(&self, revision: &str, path: &str) -> Result<String> {
        let id = gix::ObjectId::from_hex(revision.as_bytes()).map_err(read_error)?;
        let tree = self
            .git
            .find_commit(id)
            .and_then(|c| c.tree())
            .map_err(read_error)?;
        let entry = tree
            .lookup_entry_by_path(path)
            .map_err(read_error)?
            .ok_or_else(|| read_error(format!("Missing {path}")))?;
        let blob = entry
            .object()
            .and_then(|o| o.try_into_blob())
            .map_err(read_error)?;
        String::from_utf8(blob.data.clone()).map_err(read_error)
    }

    /// The Metro example extends service to midnight but still expects
    /// the 1440-minute tram to be absent. Inspect those exact fixture
    /// lines without evaluating JavaScript or executing repository code.
    fn current(&self, request: &Request) -> Result<PrSummary> {
        let mut pr = request.pr.clone();
        if pr.state == PrState::Open {
            pr.head_commit = self.head(&pr.head_branch)?;
            let schedule = self.read(&pr.head_commit, "schedule.js")?;
            let tests = self.read(&pr.head_commit, "schedule.test.js")?;
            let passes = schedule.contains("const LAST = 24 * 60;")
                && tests.contains("assert.equal(nextDeparture(1440), 1440);")
                && tests.contains("assert.equal(nextDeparture(1441), null);");
            pr.checks = if passes {
                ChecksRollup::Passing
            } else {
                ChecksRollup::Failing
            };
        }
        Ok(pr)
    }

    pub fn get(&self, number: u64) -> Result<PrSummary> {
        let requests = self.requests.borrow();
        let r = requests
            .iter()
            .find(|r| r.pr.number == number)
            .ok_or_else(|| ForgeError::Plan(format!("No local PR #{number}")))?;
        self.current(r)
    }

    fn change(&self, number: u64, edit: impl FnOnce(&mut Request)) -> Result<()> {
        let mut all = self.requests.borrow_mut();
        let request = all
            .iter_mut()
            .find(|r| r.pr.number == number)
            .ok_or_else(|| ForgeError::Plan(format!("No local PR #{number}")))?;
        edit(request);
        Ok(())
    }

    fn open(&self) -> Result<Vec<PrSummary>> {
        self.requests
            .borrow()
            .iter()
            .filter(|r| r.pr.state == PrState::Open)
            .map(|r| self.current(r))
            .collect()
    }
}

impl AutoLandPrs for Origin {
    fn open_prs(&self) -> Result<RepoPrState> {
        Ok(RepoPrState::new(
            PrStateReport {
                prs: self.open()?,
                truncated: false,
            },
            "metro",
        ))
    }
}

impl StackCommentSource for Origin {
    fn stack_comment(&self, number: u64) -> Result<Option<ExistingComment>> {
        Ok(self
            .requests
            .borrow()
            .iter()
            .find(|r| r.pr.number == number)
            .and_then(|r| r.comment.clone()))
    }
}

impl SubmitForge for Origin {
    fn create_pr(
        &self,
        title: &str,
        body: &str,
        head: &str,
        base: &str,
        draft: bool,
    ) -> Result<PrSummary> {
        let number = self.requests.borrow().len() as u64 + 1;
        if self.open()?.iter().any(|pr| pr.head_branch == head) {
            return Err(ForgeError::Plan(format!(
                "Duplicate local pull request for {head}"
            )));
        }
        self.head(base)?;
        let pr = PrSummary {
            number,
            title: title.into(),
            body: Some(body.into()),
            url: format!("demo://metro/{number}"),
            state: PrState::Open,
            is_draft: draft,
            head_branch: head.into(),
            base_branch: base.into(),
            head_commit: self.head(head)?,
            head_owner: Some("metro".into()),
            author: None,
            review: ReviewDecision::Approved,
            checks: ChecksRollup::None,
            merge_commit: None,
            stack: None,
        };
        self.requests
            .borrow_mut()
            .push(Request { pr, comment: None });
        self.get(number)
    }
    fn update_pr_base(&self, n: u64, base: &str) -> Result<()> {
        self.head(base)?;
        self.change(n, |r| r.pr.base_branch = base.into())
    }
    fn update_pr_text(&self, n: u64, title: Option<&str>, body: &str) -> Result<()> {
        self.change(n, |r| {
            if let Some(t) = title {
                r.pr.title = t.into();
            }
            r.pr.body = Some(body.into());
        })
    }
    fn create_comment(&self, n: u64, body: &str) -> Result<()> {
        self.change(n, |r| {
            r.comment = Some(ExistingComment {
                id: n,
                body: body.into(),
            })
        })
    }
    fn update_comment(&self, id: u64, body: &str) -> Result<()> {
        self.create_comment(id, body)
    }
    fn create_stack(&self, _: &[u64]) -> Result<u64> {
        unsupported()
    }
    fn add_to_stack(&self, _: u64, _: &[u64]) -> Result<()> {
        unsupported()
    }
    fn unstack(&self, _: u64) -> Result<Vec<u64>> {
        unsupported()
    }
}

impl LandForge for Origin {
    fn service_name(&self) -> &'static str {
        "Metro"
    }
    fn find_merged_pr(&self, head: &str) -> Result<Option<PrSummary>> {
        Ok(self
            .requests
            .borrow()
            .iter()
            .rev()
            .find(|r| r.pr.head_branch == head && r.pr.state == PrState::Merged)
            .map(|r| r.pr.clone()))
    }
    fn pr_land_state(&self, n: u64, _: &str) -> Result<PrLandState> {
        let pr = self.get(n)?;
        Ok(PrLandState {
            node_id: format!("demo-{n}"),
            state: pr.state,
            is_draft: pr.is_draft,
            mergeable: Mergeable::Mergeable,
            merge_state: if pr.checks == ChecksRollup::Passing {
                MergeStateStatus::Clean
            } else {
                MergeStateStatus::Blocked
            },
            review: pr.review,
            checks: pr.checks,
            base_branch: pr.base_branch,
            head_commit: pr.head_commit,
            merge_commit: pr.merge_commit,
            stack: None,
            auto_merge_enabled: false,
            in_merge_queue: false,
            auto_merge_allowed: false,
            queue_on_base: false,
            queue_method: None,
            allows_squash: true,
            allows_merge: false,
            allows_rebase: false,
        })
    }
    fn merge_pr(
        &self,
        n: u64,
        method: MergeMethod,
        expected: &str,
        title: Option<&str>,
        _: Option<&str>,
    ) -> Result<()> {
        let mut pr = self.get(n)?;
        if pr.head_commit != expected
            || pr.base_branch != "main"
            || pr.state != PrState::Open
            || pr.checks != ChecksRollup::Passing
            || method != MergeMethod::Squash
            || pr.is_draft
        {
            return Err(ForgeError::Plan(format!(
                "Local PR #{n} was not ready to squash."
            )));
        }
        let trunk = self.head("main")?;
        git(
            &self.dir,
            &["merge-base", "--is-ancestor", &trunk, expected],
        )?;
        let tree = git(&self.dir, &["rev-parse", &format!("{expected}^{{tree}}")])?;
        let landed = git(
            &self.dir,
            &[
                "commit-tree",
                &tree,
                "-p",
                &trunk,
                "-m",
                &format!("{} (#{n})", title.unwrap_or(&pr.title)),
            ],
        )?;
        git(
            &self.dir,
            &["update-ref", "refs/heads/main", &landed, &trunk],
        )?;
        pr.state = PrState::Merged;
        pr.merge_commit = Some(landed);
        self.change(n, |r| r.pr = pr)
    }
    fn update_pr_base(&self, n: u64, base: &str) -> Result<()> {
        SubmitForge::update_pr_base(self, n, base)
    }
    fn open_prs_based_on(&self, base: &str) -> Result<Vec<PrSummary>> {
        Ok(self
            .open()?
            .into_iter()
            .filter(|pr| pr.base_branch == base)
            .collect())
    }
    fn enable_auto_merge(
        &self,
        _: &str,
        _: MergeMethod,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
    ) -> Result<()> {
        unsupported()
    }
    fn enqueue_pr(&self, _: &str, _: &str) -> Result<()> {
        unsupported()
    }
    fn mark_ready(&self, _: &str) -> Result<()> {
        unsupported()
    }
    fn merge_stacked(
        &self,
        _: u64,
        _: MergeMethod,
        _: &str,
        _: Option<&str>,
        _: Option<&str>,
        _: bool,
    ) -> Result<AsyncMerge> {
        unsupported()
    }
    fn enqueue_stacked(&self, _: u64, _: &str) -> Result<AsyncMerge> {
        unsupported()
    }
    fn await_restack(&self, _: u64, _: &str) -> Result<Restack> {
        unsupported()
    }
}
