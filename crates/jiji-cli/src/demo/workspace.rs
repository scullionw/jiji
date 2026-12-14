//! The plans need a hosting identity. Only the in-memory view given to the
//! planners has one. Git sees precisely one local directory, also checked
//! at the instant we push. There is no HTTP client in this walkthrough.
use jiji_core::{
    jj::DemoRepo, snapshot::GitRemote, BackendError, JjBackend, RepoBackend, RepoSnapshot,
    UserConfigSource,
};
use jiji_forge::{
    execute_submit, parse_forge_url, plan_submit, read_autoland_records, run_autoland,
    AutoLandConfig, AutoLandPhase, AutoLandPrs, AutoLandRecord, AutoLandState, ForgeRepo,
    MutationLock, StopSignal, SubmitHead, SubmitOptions, SubmitVcs, WorkflowRepo,
};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::origin::Origin;
use crate::{Error, Result};

pub(super) const TOP: &str = "format-time";
pub(super) const BASE: &str = "midnight";
type VcsResult<T> = std::result::Result<T, BackendError>;

pub(super) struct Workspace {
    pub demo: DemoRepo,
    pub backend: JjBackend,
    pub origin: Origin,
    pub repo: ForgeRepo,
    actual: GitRemote,
    logical: GitRemote,
    record: PathBuf,
}

impl Workspace {
    pub fn new() -> Result<Self> {
        let (demo, path) = DemoRepo::with_origin()?;
        let origin = Origin::new(path.clone())?;
        let backend = JjBackend::with_user_config(UserConfigSource::None);
        let snapshot = backend.refresh(demo.path())?;
        let [actual] = snapshot.git_remotes.as_slice() else {
            return Err(Error::new("demo_failed", "Expected a single local origin."));
        };
        if actual.name != "origin"
            || Path::new(&actual.url).canonicalize()? != path.canonicalize()?
            || actual.push_url.as_deref() != Some(actual.url.as_str())
        {
            return Err(Error::new(
                "demo_failed",
                format!("Expected a local push URL. {actual:?}"),
            ));
        }
        let url = "https://github.com/metro/demo.git".to_owned();
        let repo = parse_forge_url("origin", &url).expect("constant project name");
        let logical = GitRemote {
            name: actual.name.clone(),
            url: url.clone(),
            push_url: Some(url),
        };
        let record = demo.data_dir().join("watch.json");
        let ws = Self {
            backend,
            demo,
            repo,
            origin,
            actual: actual.clone(),
            logical,
            record,
        };
        SubmitVcs::push_confirmed(&ws, &["main".to_owned()], &ws.actual, None)?;
        Ok(ws)
    }

    pub fn publish(&self, head: SubmitHead, options: SubmitOptions) -> Result<()> {
        let plan = plan_submit(
            &self.read_snapshot()?,
            &self.origin.open_prs()?,
            &self.repo,
            &head,
            &self.origin,
            None,
            &options,
        )?;
        let outcome = execute_submit(&plan, &Push(self), &self.origin)?;
        if outcome.failed {
            let detail = outcome
                .steps
                .iter()
                .filter_map(|s| s.detail.as_deref())
                .collect::<Vec<_>>()
                .join("\n");
            return Err(Error::new(
                "demo_failed",
                format!("Local publication failed. {detail}"),
            ));
        }
        Ok(())
    }

    /// Drive one round, then deliberately stop at the next wait. Read
    /// the resulting job from disk to exercise actual watch resumption.
    pub fn poll(&self, initial: AutoLandState) -> Result<(AutoLandState, Vec<String>)> {
        let workspace = self.read_snapshot()?.repo_path;
        let lock = MutationLock::acquire(self.path())?;
        let mut config = AutoLandConfig::for_watch(&lock, TOP)?;
        drop(lock);
        config.poll_interval = Duration::from_millis(15);
        config.max_consecutive_errors = 1;
        let stop = StopSignal::new();
        let mut saved: io::Result<()> = Ok(());
        let mut reasons = Vec::new();
        let state = run_autoland(
            &self.repo,
            initial,
            self,
            &self.origin,
            &self.origin,
            &config,
            &stop,
            &mut |s| {
                if saved.is_ok() {
                    saved = AutoLandRecord::publish(&self.record, &workspace, s).map(|_| ());
                }
                if saved.is_err() {
                    stop.stop();
                }
                if let AutoLandPhase::Waiting { reasons: why, .. } = &s.phase {
                    reasons.clone_from(why);
                    stop.stop();
                }
            },
        );
        saved?;
        if let AutoLandPhase::Failed { message } = state.phase {
            return Err(Error::new("demo_failed", message));
        }
        let restored = read_autoland_records(&self.record)?
            .into_iter()
            .find(|r| r.is_for(&workspace, TOP))
            .map(|r| r.state);
        if restored.as_ref() != Some(&state) {
            return Err(Error::new(
                "demo_failed",
                "Could not read the saved Metro watch.",
            ));
        }
        Ok((restored.unwrap(), reasons))
    }
}

impl WorkflowRepo for Workspace {
    fn backend(&self) -> &dyn RepoBackend {
        &self.backend
    }
    fn path(&self) -> &Path {
        self.demo.path()
    }
    fn read_snapshot(&self) -> VcsResult<RepoSnapshot> {
        let mut view = self.backend.open(self.path())?;
        if view.git_remotes.as_slice() != std::slice::from_ref(&self.actual) {
            return Err(BackendError::StalePreview);
        }
        view.git_remotes = vec![self.logical.clone()];
        Ok(view)
    }
}

struct Push<'a>(&'a Workspace);
impl SubmitVcs for Push<'_> {
    fn push_confirmed(
        &self,
        bookmarks: &[String],
        dest: &GitRemote,
        expected: Option<&str>,
    ) -> VcsResult<String> {
        if dest != &self.0.logical {
            return Err(BackendError::StalePreview);
        }
        self.0.push_confirmed(bookmarks, &self.0.actual, expected)
    }
    fn create_batch(
        &self,
        targets: &[(String, String)],
        expected: Option<&str>,
    ) -> VcsResult<(String, Option<String>)> {
        self.0.create_batch(targets, expected)
    }
    fn push_bookmarks(&self, _: &[String], _: &str) -> VcsResult<String> {
        Err(BackendError::StalePreview)
    }
    fn create_bookmark(&self, _: &str, _: &str) -> VcsResult<String> {
        Err(BackendError::StalePreview)
    }
}
