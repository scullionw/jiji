//! The desktop and CLI share the same connection and workflow interfaces.
//! A connection belongs to one service host. Each workflow is bound to one project.
use crate::github::feedback::Feedback;
use crate::{
    CiRerunReport, ForgeError, ForgeRepo, GitHubClient, LandForge, LandRepoForge, PrSummary,
    ReadinessForge, RepoForge, RepoPrState, SubmitForge,
};

pub fn connect(repo: Option<&ForgeRepo>, token: &str) -> Result<Box<dyn ForgeClient>, ForgeError> {
    if let Some(repo) = repo.filter(|r| r.provider != crate::ForgeProvider::GitHub) {
        return Ok(Box::new(crate::hosted::Hosted::new(repo, token)?));
    }
    Ok(Box::new(match repo {
        Some(repo) => GitHubClient::for_repo(repo, token)?,
        None => GitHubClient::for_github_com(token)?,
    }))
}

pub trait Publishing: SubmitForge + ReadinessForge + crate::ShipForge {}
impl<T: SubmitForge + ReadinessForge + crate::ShipForge> Publishing for T {}

/// What the host asks of the forge with a token in hand, and the engines'
/// own seams over the same connection.
pub trait ForgeClient: Send + Sync {
    /// The login the token authenticates as.
    fn viewer(&self) -> Result<String, ForgeError>;
    /// The repo's open pull requests, the one batched query badges and
    /// every plan hang on.
    fn open_prs(&self, repo: &ForgeRepo) -> Result<RepoPrState, ForgeError>;
    /// One pull request by number, open or not.
    fn pr(&self, repo: &ForgeRepo, number: u64) -> Result<PrSummary, ForgeError>;
    /// Re-run the failed CI on a pull request's head commit.
    fn feedback(&self, repo: &ForgeRepo, number: u64) -> Result<Feedback, ForgeError>;
    fn rerun_failed_ci(&self, repo: &ForgeRepo, head: &str) -> Result<CiRerunReport, ForgeError>;
    fn publishing<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn Publishing + 'a>;
    fn land<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn LandForge + 'a>;
}

impl ForgeClient for GitHubClient {
    fn viewer(&self) -> Result<String, ForgeError> {
        GitHubClient::viewer(self)
    }

    fn open_prs(&self, repo: &ForgeRepo) -> Result<RepoPrState, ForgeError> {
        let report = GitHubClient::open_prs(self, &repo.owner, &repo.name)?;
        Ok(RepoPrState::new(report, &repo.owner))
    }

    fn pr(&self, repo: &ForgeRepo, number: u64) -> Result<PrSummary, ForgeError> {
        self.pr_by_number(&repo.owner, &repo.name, number)
    }

    fn feedback(&self, repo: &ForgeRepo, number: u64) -> Result<Feedback, ForgeError> {
        self.feedback(repo, number)
    }

    fn rerun_failed_ci(&self, repo: &ForgeRepo, head: &str) -> Result<CiRerunReport, ForgeError> {
        crate::rerun_failed_ci(self, repo, head)
    }

    fn publishing<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn Publishing + 'a> {
        Box::new(RepoForge { client: self, repo })
    }

    fn land<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn LandForge + 'a> {
        Box::new(LandRepoForge { client: self, repo })
    }
}
