//! The workflow executors share one mapping to jj. Each host decides how
//! to read snapshots and how to publish the result of a write.

use crate::{LandVcs, ShipVcs, SubmitVcs, TakeOverVcs};
use jiji_core::snapshot::{LandedCheck, MutationOutcome, TakeOverRequest, TipCheck};
use jiji_core::{BackendError, RepoBackend, RepoSnapshot};
use std::path::Path;

/// One workspace, pinned for the duration of a workflow. The defaults
/// read and write the backend directly, as the CLI does.
pub trait WorkflowRepo {
    fn backend(&self) -> &dyn RepoBackend;
    fn path(&self) -> &Path;

    fn read_snapshot(&self) -> Result<RepoSnapshot, BackendError> {
        self.backend().open(self.path())
    }

    fn run(
        &self,
        action: impl FnOnce(&dyn RepoBackend, &Path) -> Result<MutationOutcome, BackendError>,
    ) -> Result<String, BackendError> {
        action(self.backend(), self.path()).map(|outcome| outcome.summary)
    }
}

impl<R: WorkflowRepo> SubmitVcs for R {
    fn push_confirmed(
        &self,
        bookmarks: &[String],
        remote: &jiji_core::snapshot::GitRemote,
        expected: Option<&str>,
    ) -> Result<String, BackendError> {
        self.run(|backend, path| {
            backend.push_checked(
                path,
                bookmarks,
                Some(&remote.name),
                Some((remote, expected)),
            )
        })
    }

    fn create_batch(
        &self,
        targets: &[(String, String)],
        expected: Option<&str>,
    ) -> Result<(String, Option<String>), BackendError> {
        let mut op = None;
        let summary = self.run(|backend, path| {
            let outcome = backend.create_publish_bookmarks(path, targets, expected)?;
            op = outcome.operation_id.clone();
            Ok(outcome)
        })?;
        Ok((summary, op))
    }

    fn push_bookmarks(&self, bookmarks: &[String], remote: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.push_bookmarks(path, bookmarks, Some(remote)))
    }

    fn create_bookmark(&self, name: &str, change: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.create_bookmark(path, name, change))
    }
}

impl<R: WorkflowRepo> TakeOverVcs for R {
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

impl<R: WorkflowRepo> LandVcs for R {
    fn git_fetch(&self, remote: &str) -> Result<String, BackendError> {
        self.run(|backend, path| backend.git_fetch(path, Some(&[remote.to_owned()])))
    }

    fn snapshot(&self) -> Result<RepoSnapshot, BackendError> {
        self.read_snapshot()
    }

    fn rebase_onto_trunk(
        &self,
        remote: &str,
        trunk: &str,
        root_change: &str,
        landed: &[String],
    ) -> Result<String, BackendError> {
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
        self.backend().branches_resting_on(self.path(), commits)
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
        self.backend()
            .landed_check(self.path(), remote, trunk, landing, head, bottom, top)
    }

    fn lands_as_tip(
        &self,
        remote: &str,
        trunk: &str,
        bottom: &str,
        first_top: &str,
        tip: &str,
    ) -> Result<TipCheck, BackendError> {
        self.backend()
            .lands_as_tip(self.path(), remote, trunk, bottom, first_top, tip)
    }
}

impl<R: WorkflowRepo> ShipVcs for R {
    fn snapshot(&self) -> Result<RepoSnapshot, BackendError> {
        self.read_snapshot()
    }

    fn rebase_onto_trunk(&self, root_change: &str) -> Result<String, BackendError> {
        // Ship moves the local trunk bookmark onto the stack and pushes
        // it, so the stack goes onto that bookmark, unpushed commits and
        // all: they ship with it.
        let trunk_target = self
            .read_snapshot()?
            .bookmarks
            .into_iter()
            .find(|b| b.is_trunk)
            .map(|b| b.target)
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
