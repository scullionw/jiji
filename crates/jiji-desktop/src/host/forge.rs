//! Forge-facing host calls: the GitHub connection behind the Publish
//! section. Thin over `jiji-forge`, like the repo calls stay thin over
//! `jiji-core`. Every call goes through one [`Forge`], which blocks on the
//! network, the keychain, or a `gh` subprocess in the app; an offline run
//! has one that reaches nothing, and tests put GitHub as they captured it
//! there (`testing::forge`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use jiji_core::snapshot::{GitRemote, LandedCheck, RepoSnapshot, TakeOverRequest, TipCheck};
use jiji_core::BackendError;
use jiji_forge::github::feedback::Feedback;
use jiji_forge::{
    detect_github_repo, execute_land, execute_ship, execute_submit, execute_take_over,
    no_github_remote, plan_give_back, plan_land, plan_ship, plan_submit, plan_take_over,
    pr_template_candidates, resolve_token, AutoLandPrs, CiRerunReport, ForgeAuth, ForgeError,
    ForgeRepo, ForgeStatus, GitHubClient, KeychainTokenStore, LandForge, LandOptions, LandOutcome,
    LandPlan, LandRepoForge, LandVcs, PrSummary, PrTemplate, PublishStack, RepoForge, RepoPrState,
    ReadinessForge, ReadinessPlan, ResolvedToken, ShipOutcome, ShipPlan, ShipVcs, SubmitForge, SubmitHead, SubmitOptions,
    SubmitOutcome, SubmitPlan, SubmitVcs, TakeOverOutcome, TakeOverPlan, TakeOverTarget,
    TakeOverVcs, TokenSource, TokenStore as _,
};

use super::{CommandError, Host, HostResult};

/// Where the host's forge calls go, and the token they go with.
pub trait Forge: Send + Sync {
    /// The token to act with on `repo`'s host, and where it came from;
    /// `None` when there is none anywhere.
    fn token(&self, repo: Option<&ForgeRepo>) -> Result<Option<ResolvedToken>, ForgeError>;
    /// Keep a token the forge just accepted as Jiji's own.
    fn store_token(&self, repo: Option<&ForgeRepo>, token: &str) -> Result<(), ForgeError>;
    /// Forget Jiji's own token; one from elsewhere stays where it is.
    fn delete_token(&self, repo: Option<&ForgeRepo>) -> Result<(), ForgeError>;
    /// A client acting with `token` on `repo`'s host, github.com's without
    /// one.
    fn client(
        &self,
        repo: Option<&ForgeRepo>,
        token: &str,
    ) -> Result<Box<dyn ForgeClient>, ForgeError>;
    /// Nothing may be reached from this run, so nothing fetches on its own
    /// either: `jj git fetch` would use the user's Git credentials.
    fn offline(&self) -> bool {
        false
    }
}

pub trait Publishing: SubmitForge + ReadinessForge + jiji_forge::ShipForge {}
impl<T: SubmitForge + ReadinessForge + jiji_forge::ShipForge> Publishing for T {}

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

/// GitHub, with the user's own token: the keychain's, the environment's,
/// or the `gh` CLI's. Every read of the user's credentials comes through
/// here.
pub struct GitHub;

/// Token storage keys off the forge host, so a GitHub Enterprise remote
/// keeps its token separate from github.com's.
fn hostname(repo: Option<&ForgeRepo>) -> &str {
    repo.map_or("github.com", |r| r.host.as_str())
}

fn token_store(repo: Option<&ForgeRepo>) -> KeychainTokenStore {
    KeychainTokenStore::new(hostname(repo))
}

impl Forge for GitHub {
    /// Under test there is never one. Tests must not read real
    /// credentials, and without a token nothing downstream talks to the
    /// forge, so a test that puts a repo on screen stays off the network.
    fn token(&self, repo: Option<&ForgeRepo>) -> Result<Option<ResolvedToken>, ForgeError> {
        if cfg!(test) {
            return Ok(None);
        }
        resolve_token(&token_store(repo))
    }

    fn store_token(&self, repo: Option<&ForgeRepo>, token: &str) -> Result<(), ForgeError> {
        token_store(repo).set(token)
    }

    fn delete_token(&self, repo: Option<&ForgeRepo>) -> Result<(), ForgeError> {
        token_store(repo).delete()
    }

    fn client(
        &self,
        repo: Option<&ForgeRepo>,
        token: &str,
    ) -> Result<Box<dyn ForgeClient>, ForgeError> {
        Ok(Box::new(match repo {
            Some(repo) => GitHubClient::for_repo(repo, token)?,
            None => GitHubClient::for_github_com(token)?,
        }))
    }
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
        jiji_forge::rerun_failed_ci(self, repo, head)
    }

    fn publishing<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn Publishing + 'a> {
        Box::new(RepoForge { client: self, repo })
    }

    fn land<'a>(&'a self, repo: &'a ForgeRepo) -> Box<dyn LandForge + 'a> {
        Box::new(LandRepoForge { client: self, repo })
    }
}

/// A run with `JIJI_OFFLINE=1`: no token is looked up anywhere, and
/// nothing is asked of GitHub, so Publish reads as not connected.
pub struct Offline;

impl Forge for Offline {
    fn token(&self, _: Option<&ForgeRepo>) -> Result<Option<ResolvedToken>, ForgeError> {
        Ok(None)
    }

    fn store_token(&self, _: Option<&ForgeRepo>, _: &str) -> Result<(), ForgeError> {
        Err(offline())
    }

    fn delete_token(&self, _: Option<&ForgeRepo>) -> Result<(), ForgeError> {
        Ok(())
    }

    fn client(&self, _: Option<&ForgeRepo>, _: &str) -> Result<Box<dyn ForgeClient>, ForgeError> {
        Err(offline())
    }

    fn offline(&self) -> bool {
        true
    }
}

fn offline() -> ForgeError {
    ForgeError::Network("this run is offline (JIJI_OFFLINE=1)".into())
}

/// The open-PR half of a client, as the auto-land loop reads it every
/// round.
pub(crate) struct OpenPrs<'a> {
    pub(crate) client: &'a dyn ForgeClient,
    pub(crate) repo: &'a ForgeRepo,
}

impl AutoLandPrs for OpenPrs<'_> {
    fn open_prs(&self) -> Result<RepoPrState, ForgeError> {
        self.client.open_prs(self.repo)
    }
}

/// A client carries authentication, its connection pool and the host's
/// GraphQL capabilities. Changing credentials replaces the whole session.
struct Account {
    credential: ResolvedToken,
    client: Arc<dyn ForgeClient>,
    login: Mutex<Option<String>>,
}

impl Account {
    fn auth(&self, verify: bool) -> Result<ForgeAuth, ForgeError> {
        let mut login = self.login.lock().expect("forge login lock poisoned");
        if verify && login.is_none() {
            *login = Some(self.client.viewer()?);
        }
        Ok(ForgeAuth {
            source: Some(self.credential.source),
            login: login.clone(),
        })
    }
}

pub struct ForgeState {
    pub(crate) api: Box<dyn Forge>,
    accounts: Mutex<HashMap<String, Arc<Account>>>,
}

impl ForgeState {
    pub fn new(api: Box<dyn Forge>) -> Self {
        Self {
            api,
            accounts: Mutex::default(),
        }
    }

    fn account(&self, repo: Option<&ForgeRepo>) -> Result<Option<Arc<Account>>, ForgeError> {
        let resolved = self.api.token(repo)?;
        self.for_token(repo, resolved)
    }

    fn for_token(
        &self,
        repo: Option<&ForgeRepo>,
        resolved: Option<ResolvedToken>,
    ) -> Result<Option<Arc<Account>>, ForgeError> {
        let host = hostname(repo);
        let mut accounts = self.accounts.lock().expect("forge state lock poisoned");
        let Some(credential) = resolved else {
            accounts.remove(host);
            return Ok(None);
        };
        if let Some(known) = accounts.get(host) {
            if known.credential.source == credential.source
                && known.credential.token == credential.token
            {
                return Ok(Some(known.clone()));
            }
        }
        let client = self.api.client(repo, &credential.token)?;
        let account = Arc::new(Account {
            credential,
            client: Arc::from(client),
            login: Mutex::default(),
        });
        accounts.insert(host.to_owned(), account.clone());
        Ok(Some(account))
    }
}

/// An edit or remote change can leave every planned action identical.
/// Keep URLs (potentially containing credentials) out of serializable plans.
#[derive(Clone)]
pub struct Preview<P> {
    repo: Option<ForgeRepo>,
    remotes: Vec<GitRemote>,
    operation: Option<String>,
    path: String,
    plan: P,
}

impl<P> std::ops::Deref for Preview<P> {
    type Target = P;
    fn deref(&self) -> &P {
        &self.plan
    }
}

impl<P> Preview<P> {
    fn new(snapshot: &RepoSnapshot, repo: Option<ForgeRepo>, plan: P) -> Self {
        Self {
            repo,
            remotes: snapshot.git_remotes.clone(),
            operation: snapshot.operations.first().map(|op| op.id.clone()),
            path: snapshot.repo_path.clone(),
            plan,
        }
    }

    fn refresh(&self, host: &Host, path: &str, verb: &str) -> HostResult<Arc<RepoSnapshot>> {
        if self.path != path {
            return Err(plan_stale("The workspace", verb));
        }
        host.refresh_snapshot(path)?;
        let snapshot = host.workflow_snapshot(path)?;
        if snapshot.git_remotes != self.remotes || host.detected_repo(path) != self.repo {
            return Err(plan_stale("The remote", verb));
        }
        if snapshot.operations.first().map(|op| &op.id) != self.operation.as_ref() {
            return Err(plan_stale("The repository", verb));
        }
        Ok(snapshot)
    }
}

fn plan_stale(what: &str, verb: &str) -> CommandError {
    CommandError::new(
        "plan_stale",
        format!(
            "{what} changed since this plan was made; review the updated plan and {verb} again"
        ),
    )
}

impl Host {
    /// The GitHub repo behind an open repo's remotes, when there is one.
    pub(crate) fn detected_repo(&self, repo_path: &str) -> Option<ForgeRepo> {
        let remotes = self.current_git_remotes(repo_path);
        detect_github_repo(remotes.iter().map(|r| (r.name.as_str(), r.url.as_str())))
    }

    fn connection_status(&self, repo_path: &str, verify: bool) -> HostResult<ForgeStatus> {
        let repo = self.detected_repo(repo_path);
        let account = if repo.is_some() {
            self.forge.account(repo.as_ref())?
        } else {
            None
        };
        let auth = match account {
            Some(account) => account.auth(verify)?,
            None => ForgeAuth {
                source: None,
                login: None,
            },
        };
        Ok(ForgeStatus { repo, auth })
    }

    pub fn forge_status(&self, repo_path: &str) -> HostResult<ForgeStatus> {
        self.connection_status(repo_path, false)
    }

    pub fn forge_verify(&self, repo_path: &str) -> HostResult<ForgeStatus> {
        self.connection_status(repo_path, true)
    }

    /// The in-app login: validate the pasted token against the API, then
    /// store it in the system keychain. An invalid token is refused and
    /// nothing is stored.
    pub fn forge_login(&self, repo_path: &str, token: &str) -> HostResult<()> {
        let token = token.trim();
        if token.is_empty() {
            return Err(ForgeError::AuthFailed("no token was entered".into()).into());
        }
        let repo = self.detected_repo(repo_path);
        let client = self.forge.api.client(repo.as_ref(), token)?;
        let login = client.viewer()?;
        self.forge.api.store_token(repo.as_ref(), token)?;
        let account = Account {
            credential: ResolvedToken {
                token: token.to_owned(),
                source: TokenSource::Keychain,
            },
            client: Arc::from(client),
            login: Mutex::new(Some(login)),
        };
        self.forge
            .accounts
            .lock()
            .expect("forge state lock poisoned")
            .insert(hostname(repo.as_ref()).to_owned(), Arc::new(account));
        Ok(())
    }

    /// Remove Jiji's stored token. Tokens managed outside Jiji
    /// (environment, gh CLI) are untouched.
    pub fn forge_logout(&self, repo_path: &str) -> HostResult<()> {
        let repo = self.detected_repo(repo_path);
        self.forge.api.delete_token(repo.as_ref())?;
        self.forge.for_token(repo.as_ref(), None)?;
        Ok(())
    }

    /// The connected repo and a client acting with the resolved token.
    pub(crate) fn forge_client(
        &self,
        repo_path: &str,
    ) -> HostResult<(ForgeRepo, Arc<dyn ForgeClient>)> {
        let (repo, account) = self.forge_account(repo_path)?;
        Ok((repo, account.client.clone()))
    }

    fn forge_account(&self, repo_path: &str) -> HostResult<(ForgeRepo, Arc<Account>)> {
        let repo = self.detected_repo(repo_path).ok_or_else(no_github_remote)?;
        let account = self
            .forge
            .account(Some(&repo))?
            .ok_or(ForgeError::NoToken)?;
        Ok((repo, account))
    }

    /// Re-resolve on every refresh. A rotated token can belong to another
    /// user even when it came from the same credential store.
    pub fn forge_prs(&self, repo_path: &str) -> HostResult<(ForgeStatus, RepoPrState)> {
        let (repo, account) = self.forge_account(repo_path)?;
        let auth = account.auth(true)?;
        let prs = account.client.open_prs(&repo).inspect_err(|err| {
            if matches!(err, ForgeError::AuthFailed(_)) {
                *account.login.lock().expect("forge login lock poisoned") = None;
            }
        })?;
        Ok((
            ForgeStatus {
                repo: Some(repo),
                auth,
            },
            prs,
        ))
    }

    /// The connected repo, its client, and fresh open-PR state — what the
    /// submit and land calls start from.
    fn submit_context(
        &self,
        repo_path: &str,
    ) -> HostResult<(ForgeRepo, Arc<dyn ForgeClient>, RepoPrState)> {
        let (repo, client) = self.forge_client(repo_path)?;
        let prs = client.open_prs(&repo)?;
        Ok((repo, client, prs))
    }

    /// The repo's PR template from the trunk tree, when one exists.
    fn pr_template(&self, repo_path: &str) -> Option<PrTemplate> {
        self.trunk_text_file(repo_path, &pr_template_candidates())
            .map(|(path, text)| PrTemplate { path, text })
    }

    /// Plan submitting the stack under a head. Read-only — GitHub is asked
    /// for fresh open-PR state and existing stack comments, nothing else
    /// runs.
    pub fn submit_plan(
        &self,
        repo_path: &str,
        head: &SubmitHead,
        options: Option<SubmitOptions>,
    ) -> HostResult<Preview<SubmitPlan>> {
        let snapshot = self.workflow_snapshot(repo_path)?;
        let (repo, client, prs) = self.submit_context(repo_path)?;
        let template = self.pr_template(repo_path);
        let forge = client.publishing(&repo);
        let plan = plan_submit(
            &snapshot,
            &prs,
            &repo,
            head,
            &*forge,
            template.as_ref(),
            &options.unwrap_or_default(),
        )?;
        drop(forge);
        Ok(Preview::new(&snapshot, Some(repo), plan))
    }

    /// Execute a confirmed submit plan. The plan is re-derived first,
    /// under the options the confirmed plan carries, and refused when it
    /// no longer matches what the user confirmed.
    pub fn submit_stack(
        &self,
        repo_path: &str,
        head: &SubmitHead,
        plan: &Preview<SubmitPlan>,
    ) -> HostResult<SubmitOutcome> {
        let snapshot = plan.refresh(self, repo_path, "publish")?;
        let (repo, client, prs) = self.submit_context(repo_path)?;
        let template = self.pr_template(repo_path);
        let forge = client.publishing(&repo);
        let fresh = plan_submit(
            &snapshot,
            &prs,
            &repo,
            head,
            &*forge,
            template.as_ref(),
            &plan.options,
        )?;
        if fresh.actions != plan.actions {
            return Err(plan_stale("The stack or its pull requests", "publish"));
        }
        let vcs = HostVcs {
            host: self,
            repo_path: repo_path.to_owned(),
        };
        execute_submit(&fresh, &vcs, &*forge).map_err(Into::into)
    }

    /// PR numbers belong to one upstream repository even if a remote is edited.
    pub fn set_readiness(
        &self,
        path: &str,
        expected: &ForgeRepo,
        plan: &ReadinessPlan,
    ) -> HostResult<()> {
        let (repo, client) = self.forge_client(path)?;
        if repo != *expected {
            return Err(plan_stale("The GitHub repository", "change review status"));
        }
        let outcome = jiji_forge::execute_readiness(plan, &*client.publishing(&repo))?;
        if outcome.failed {
            let errors = outcome
                .steps
                .into_iter()
                .filter(|step| step.status == jiji_forge::SubmitStepStatus::Failed)
                .map(|step| {
                    format!(
                        "#{} — {}",
                        step.action.number(),
                        step.detail.unwrap_or_default()
                    )
                })
                .collect::<Vec<_>>();
            return Err(CommandError::new("readiness_failed", errors.join("\n")));
        }
        Ok(())
    }

    /// Look up a PR directly, including closed pull requests.
    pub fn forge_pr(&self, repo_path: &str, number: u64) -> HostResult<PrSummary> {
        let (repo, client) = self.forge_client(repo_path)?;
        client.pr(&repo, number).map_err(Into::into)
    }

    pub fn feedback(&self, path: &str, number: u64) -> HostResult<Feedback> {
        let (repo, client) = self.forge_client(path)?;
        Ok(client.feedback(&repo, number)?)
    }

    /// Plan taking over the pull request `number`. Read-only: GitHub is
    /// asked for that pull request as it is now, so that one that has
    /// closed, merged or come from a fork is told as that.
    pub fn take_over_plan(&self, repo_path: &str, number: u64) -> HostResult<TakeOverPlan> {
        let snapshot = self.workflow_snapshot(repo_path)?;
        let (repo, client) = self.forge_client(repo_path)?;
        let pr = client.pr(&repo, number)?;
        // The other open pull requests say who is in a GitHub stack with
        // it; they are asked for only when it is in one.
        let open = match pr.stack {
            Some(_) => client.open_prs(&repo)?.report.prs,
            None => Vec::new(),
        };
        Ok(plan_take_over(&snapshot, &repo, &pr, &open))
    }

    /// Plan giving back the pull request `number`, which was taken over.
    /// Read-only, and GitHub is not asked: `pr` is the pull request as the
    /// stack already shows it, and gives the plan its title.
    pub fn give_back_plan(
        &self,
        repo_path: &str,
        number: u64,
        pr: Option<&PrSummary>,
    ) -> HostResult<TakeOverPlan> {
        let snapshot = self.workflow_snapshot(repo_path)?;
        plan_give_back(
            &snapshot,
            pr.map(std::slice::from_ref).unwrap_or_default(),
            &TakeOverTarget::Number(number),
        )
        .map_err(Into::into)
    }

    /// Run a take-over or a give-back the user confirmed. The plan is
    /// made again first, and refused when it is no longer the one the
    /// user saw.
    pub fn take_over(&self, repo_path: &str, plan: &TakeOverPlan) -> HostResult<TakeOverOutcome> {
        let fresh = if plan.giving_back {
            self.give_back_plan(repo_path, plan.number, None)?
        } else {
            self.take_over_plan(repo_path, plan.number)?
        };
        if fresh.actions != plan.actions || !fresh.blockers.is_empty() {
            return Err(plan_stale(
                "The pull request or its branch",
                if plan.giving_back {
                    "give it back"
                } else {
                    "take it over"
                },
            ));
        }
        let vcs = HostVcs {
            host: self,
            repo_path: repo_path.to_owned(),
        };
        execute_take_over(&fresh, &vcs).map_err(Into::into)
    }

    /// Re-run the failed GitHub Actions runs on a PR's head. The PR is
    /// re-fetched first so the re-run targets the head GitHub currently
    /// has.
    pub fn rerun_failed_ci(&self, repo_path: &str, number: u64) -> HostResult<CiRerunReport> {
        let (repo, client) = self.forge_client(repo_path)?;
        let pr = client.pr(&repo, number)?;
        client
            .rerun_failed_ci(&repo, &pr.head_commit)
            .map_err(Into::into)
    }

    /// Complete local stacks for Publish, without changing the graph view.
    pub fn publish_stacks(
        &self,
        repo_path: &str,
        prs: Option<&RepoPrState>,
    ) -> HostResult<(Arc<RepoSnapshot>, Vec<PublishStack>)> {
        let snapshot = self.workflow_snapshot(repo_path)?;
        let stacks = jiji_forge::discover_stacks(&snapshot, prs);
        Ok((snapshot, stacks))
    }

    /// Plan landing the stack under a bookmark. Read-only.
    pub fn land_plan(
        &self,
        repo_path: &str,
        head_bookmark: &str,
        options: Option<LandOptions>,
    ) -> HostResult<Preview<LandPlan>> {
        let snapshot = self.workflow_snapshot(repo_path)?;
        let (repo, client, prs) = self.submit_context(repo_path)?;
        let forge = client.land(&repo);
        // Planning asks the repository whether merges GitHub reports are
        // on trunk here; it reads, nothing more.
        let vcs = HostVcs {
            host: self,
            repo_path: repo_path.to_owned(),
        };
        let plan = plan_land(
            &snapshot,
            &prs,
            &repo,
            head_bookmark,
            &*forge,
            &vcs,
            &options.unwrap_or_default(),
        )?;
        drop(forge);
        Ok(Preview::new(&snapshot, Some(repo), plan))
    }

    /// Execute a confirmed land plan, re-derived under the options the
    /// confirmed plan carries; the merge step re-checks GitHub once more
    /// just before merging.
    pub fn land_stack(
        &self,
        repo_path: &str,
        head_bookmark: &str,
        plan: &Preview<LandPlan>,
    ) -> HostResult<LandOutcome> {
        let snapshot = plan.refresh(self, repo_path, "land")?;
        let (repo, client, prs) = self.submit_context(repo_path)?;
        let forge = client.land(&repo);
        let vcs = HostVcs {
            host: self,
            repo_path: repo_path.to_owned(),
        };
        let fresh = plan_land(
            &snapshot,
            &prs,
            &repo,
            head_bookmark,
            &*forge,
            &vcs,
            &plan.options,
        )?;
        if fresh.actions != plan.actions {
            return Err(plan_stale("The stack or its pull requests", "land"));
        }
        execute_land(&fresh, &vcs, &*forge).map_err(Into::into)
    }

    /// Plan shipping the stack under a change directly to trunk.
    fn ship_target(&self, path: &str) -> HostResult<(GitRemote, Option<ForgeRepo>)> {
        jiji_forge::ship_target(&self.current_git_remotes(path))
            .map(|(target, repo)| (target.clone(), repo))
            .ok_or_else(|| {
                CommandError::new("no_remote", "This repository has no Git remote to ship to")
            })
    }

    /// Fetch first, then pin the destination as well as the planned actions.
    pub fn ship_plan(&self, path: &str, head: &str) -> HostResult<Preview<ShipPlan>> {
        let (target, repo) = self.ship_target(path)?;
        self.mutate(path, |backend, path| {
            backend.git_fetch(path, Some(std::slice::from_ref(&target.name)))
        })?;
        let snapshot = self.workflow_snapshot(path)?;
        if !snapshot.git_remotes.contains(&target) {
            return Err(plan_stale("The remote", "ship"));
        }
        let side = self.ship_side(repo.as_ref())?;
        let prs = side.as_ref().map(|(_, prs)| prs);
        let mut plan = plan_ship(&snapshot, prs, &target.name, head)?;
        if repo.is_some() && prs.is_none() {
            plan.warnings
                .push(jiji_forge::SHIPPED_WITHOUT_GITHUB.into());
        }
        Ok(Preview::new(&snapshot, repo, plan))
    }

    /// Only a plain remote or an absent token can skip the PR read.
    fn ship_side(
        &self,
        repo: Option<&ForgeRepo>,
    ) -> HostResult<Option<(Arc<dyn ForgeClient>, RepoPrState)>> {
        let Some(repo) = repo else { return Ok(None) };
        let Some(account) = self.forge.account(Some(repo))? else {
            return Ok(None);
        };
        let prs = account.client.open_prs(repo)?;
        Ok(Some((account.client.clone(), prs)))
    }

    /// No second fetch. Keep the push lease from the confirmed preview.
    pub fn ship_stack(
        &self,
        repo_path: &str,
        preview: &Preview<ShipPlan>,
    ) -> HostResult<ShipOutcome> {
        let snapshot = preview.refresh(self, repo_path, "ship")?;
        let repo = &preview.repo;
        let side = self.ship_side(repo.as_ref())?;
        let prs = side.as_ref().map(|(_, prs)| prs);
        let fresh = plan_ship(&snapshot, prs, &preview.remote, &preview.head_change)?;
        if fresh.actions != preview.actions {
            return Err(plan_stale("The stack or its pull requests", "ship"));
        }
        let vcs = HostVcs {
            host: self,
            repo_path: repo_path.to_owned(),
        };
        let forge = side
            .as_ref()
            .zip(repo.as_ref())
            .map(|((client, _), repo)| client.publishing(repo));
        execute_ship(
            &fresh,
            &vcs,
            forge.as_deref().map(|f| f as &dyn jiji_forge::ShipForge),
        )
        .map_err(Into::into)
    }
}

/// The executors' jj half: every mutation runs through `Host::mutate`, so
/// the snapshot republishes to every surface after each step. The repo path
/// is pinned at construction, so a flow in progress keeps mutating its own
/// repo while other tabs own the screen.
pub(crate) struct HostVcs<'a> {
    pub(crate) host: &'a Host,
    pub(crate) repo_path: String,
}

impl HostVcs<'_> {
    fn run(
        &self,
        action: impl FnOnce(
            &dyn jiji_core::RepoBackend,
            &std::path::Path,
        ) -> Result<jiji_core::snapshot::MutationOutcome, BackendError>,
    ) -> Result<String, BackendError> {
        self.host
            .mutate(&self.repo_path, action)
            .map(|outcome| outcome.summary)
            .map_err(|err| BackendError::MutationFailed(err.message))
    }
}

impl SubmitVcs for HostVcs<'_> {
    fn push_bookmarks(&self, bookmarks: &[String], remote: &str) -> Result<String, BackendError> {
        self.host
            .push_and_publish(&self.repo_path, bookmarks, remote)
            .map(|outcome| outcome.summary)
            .map_err(|err| BackendError::MutationFailed(err.message))
    }

    fn create_bookmark(&self, name: &str, change: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.create_bookmark(path, name, change))
    }
}

impl TakeOverVcs for HostVcs<'_> {
    fn fetch_branch(&self, remote: &str, bookmark: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.git_fetch_branch(path, remote, bookmark))
    }

    fn take_over(&self, request: &TakeOverRequest<'_>) -> Result<String, BackendError> {
        self.run(|backend, path| backend.take_over_branch(path, request))
    }

    fn give_back(&self, bookmark: &str, remote: &str, number: u64) -> Result<String, BackendError> {
        self.run(|backend, path| backend.give_back_branch(path, bookmark, remote, number))
    }
}

impl LandVcs for HostVcs<'_> {
    fn git_fetch(&self, remote: &str) -> Result<String, BackendError> {
        let remotes = vec![remote.to_owned()];
        self.run(|backend, path| backend.git_fetch(path, Some(&remotes)))
    }

    fn snapshot(&self) -> Result<RepoSnapshot, BackendError> {
        self.host
            .workflow_snapshot(&self.repo_path)
            .map(|snapshot| (*snapshot).clone())
    }

    fn rebase_onto_trunk(
        &self,
        remote: &str,
        trunk: &str,
        root_change: &str,
        landed: &[String],
    ) -> Result<String, BackendError> {
        // Onto the plan's trunk branch as the remote has it after the
        // fetch, the commit the landing was checked against. Not onto
        // `trunk()` or the local trunk bookmark: a fetch can change what
        // the first names, and both can be ahead with commits nobody
        // pushed.
        self.run(|backend, path| {
            backend.rebase_onto_trunk(path, remote, trunk, root_change, landed)
        })
    }

    fn push_bookmarks(&self, bookmarks: &[String], remote: &str) -> Result<String, BackendError> {
        SubmitVcs::push_bookmarks(self, bookmarks, remote)
    }

    fn delete_bookmark_at(&self, name: &str, commit: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.delete_bookmark_at(path, name, commit))
    }

    fn abandon_changes(&self, commits: &[String]) -> Result<String, BackendError> {
        // The sweep after a landing: refused while anything else sits on
        // the landed commits.
        self.run(|backend, path| backend.abandon_landed(path, commits))
    }

    fn resting_on(&self, commits: &[String]) -> Result<Vec<String>, BackendError> {
        self.host
            .backend()
            .branches_resting_on(std::path::Path::new(&self.repo_path), commits)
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
        self.host.backend().landed_check(
            std::path::Path::new(&self.repo_path),
            remote,
            trunk,
            landing,
            head,
            bottom,
            top,
        )
    }

    fn lands_as_tip(
        &self,
        remote: &str,
        trunk: &str,
        bottom: &str,
        first_top: &str,
        tip: &str,
    ) -> Result<TipCheck, BackendError> {
        self.host.backend().lands_as_tip(
            std::path::Path::new(&self.repo_path),
            remote,
            trunk,
            bottom,
            first_top,
            tip,
        )
    }
}

impl ShipVcs for HostVcs<'_> {
    fn snapshot(&self) -> Result<RepoSnapshot, BackendError> {
        LandVcs::snapshot(self)
    }

    fn rebase_onto_trunk(&self, root_change: &str) -> Result<String, BackendError> {
        // Ship moves the local trunk bookmark onto the stack and pushes
        // it, so the stack goes onto that bookmark, unpushed commits and
        // all: they ship with it.
        let trunk_target = LandVcs::snapshot(self)?
            .bookmarks
            .iter()
            .find(|b| b.is_trunk)
            .map(|b| b.target.clone())
            .ok_or_else(|| {
                BackendError::MutationFailed(
                    "the repository has no trunk bookmark to rebase onto".into(),
                )
            })?;
        self.run(|backend, path| backend.rebase_change(path, root_change, &trunk_target))
    }

    fn move_bookmark(&self, name: &str, to_change: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.move_bookmark(path, name, to_change))
    }

    fn push_bookmarks(&self, bookmarks: &[String], remote: &str) -> Result<String, BackendError> {
        SubmitVcs::push_bookmarks(self, bookmarks, remote)
    }

    fn new_change(&self, parent_change: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.new_change(path, parent_change))
    }
}

#[test]
fn a_plan_expires_on_an_edit_or_remote_change_outside_the_app() {
    use std::io::Write;

    let dir = crate::testing::scratch("stale-forge-preview");
    let path = crate::testing::jj_repo(&dir, "repo");
    let (host, _events) = Host::with_backend(
        Box::new(jiji_core::JjBackend::default()),
        Box::new(Offline),
        dir.join("data"),
    );
    let snapshot = host.open_repo(&path).unwrap();
    let preview = Preview::new(&snapshot, None, ());
    preview.refresh(&host, &path, "publish").unwrap();
    std::fs::write(dir.join("repo/work"), "unseen edit").unwrap();
    let check = |preview: &Preview<()>| {
        let error = preview.refresh(&host, &path, "publish").unwrap_err();
        assert_eq!(error.code, "plan_stale");
        error.message
    };
    assert!(check(&preview).contains("repository"));
    let updated = host.snapshot_for(&path).unwrap();
    assert_eq!(snapshot.working_copy, updated.working_copy);
    let preview = Preview::new(&updated, None, ());
    let mut config = std::fs::OpenOptions::new()
        .append(true)
        .open(dir.join("repo/.git/config"))
        .unwrap();
    writeln!(
        config,
        "[remote \"origin\"]\nurl = git@github.com:other/project.git"
    )
    .unwrap();
    assert!(check(&preview).contains("remote"));
    host.close_repo(&path);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_verified_client_is_shared_only_for_the_same_host_and_credential() {
    let state = ForgeState::new(crate::testing::forge::Fixture::mock_stack().boxed());
    let mut repo = detect_github_repo([("origin", "git@github.com:owner/a.git")]).unwrap();
    let token = |value: &str| {
        Some(ResolvedToken {
            source: TokenSource::Environment,
            token: value.into(),
        })
    };
    let first = state.for_token(None, token("one")).unwrap().unwrap();
    assert!(first.auth(true).unwrap().login.is_some());
    let same = state.for_token(Some(&repo), token("one")).unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &same));
    repo.host = "other.example".into();
    let other = state.for_token(Some(&repo), token("one")).unwrap().unwrap();
    assert_eq!(other.auth(false).unwrap().login, None);
    let rotated = state.for_token(None, token("two")).unwrap().unwrap();
    assert_eq!(rotated.auth(false).unwrap().login, None);
    state.for_token(None, None).unwrap();
    let fresh = state.for_token(None, token("two")).unwrap().unwrap();
    assert!(!Arc::ptr_eq(&fresh, &rotated));
}
