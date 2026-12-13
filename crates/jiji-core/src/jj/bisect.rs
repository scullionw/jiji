//! A pinned bisect range with replayable marks. A test checkout is not a
//! jj workspace. It cannot move a bookmark or leave a stale working copy.
use super::*;
use crate::bisect::{Checkout, Checkpoint, Range, Revision, Step, Mark};

use jj_lib::bisect::{BisectionResult, Bisector, Evaluation, NextStep};
use jj_lib::local_working_copy::{TreeState, TreeStateSettings};
use sha2::{Digest, Sha256};

struct History {
    repo: Arc<ReadonlyRepo>,
    input: Arc<ResolvedRevsetExpression>,
    settings: TreeStateSettings,
    total: usize,
}

#[derive(Clone)]
pub struct Search {
    history: Arc<History>,
    checkpoint: Checkpoint,
    step: Step,
}

impl std::fmt::Debug for Search {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Search")
            .field("step", &self.step)
            .field("total", &self.total())
            .finish_non_exhaustive()
    }
}

pub(super) fn start(
    workspace: Workspace,
    head: Arc<ReadonlyRepo>,
    range: &Range,
    resume: Option<&Checkpoint>,
) -> Result<Search, BackendError> {
    let repo = if let Some(saved) = resume {
        if &saved.range != range || saved.operation.len() != head.op_id().hex().len() {
            return Err(BackendError::StalePreview);
        }
        let op_id =
            OperationId::try_from_hex(&saved.operation).ok_or(BackendError::StalePreview)?;
        let op = pollster::block_on(head.loader().load_operation(&op_id))
            .map_err(|_| BackendError::OperationMissing(saved.operation.clone()))?;
        pollster::block_on(head.loader().load_at(&op)).map_err(snapshot_err)?
    } else {
        head
    };

    let resolve = |text: &str| {
        resolve_revset_text(&workspace, repo.as_ref(), text.trim()).map_err(mutation_err)
    };
    let endpoint = |label: &str, text: &str| -> Result<CommitId, BackendError> {
        let mut ids = collect_revset(resolve(text)?, repo.as_ref(), 2)?;
        if ids.len() != 1 {
            return Err(mutation_err(format!(
                "{label} must select exactly one commit."
            )));
        }
        Ok(ids.pop().unwrap())
    };
    let input = match range {
        Range::Revset(text) => resolve(text)?,
        Range::Between { good, bad } => {
            let good = endpoint("Good", good)?;
            let bad = endpoint("Bad", bad)?;
            if good == bad
                || !pollster::block_on(repo.index().is_ancestor(&good, &bad))
                    .map_err(snapshot_err)?
            {
                return Err(mutation_err(
                    "Good must be an ancestor of Bad. Use a range revset for other searches.",
                ));
            }
            RevsetExpression::commit(good).range(&RevsetExpression::commit(bad))
        }
    };
    // Revset aliases and time-based expressions can change even at the
    // same operation. Refuse to reinterpret a saved answer in a new set.
    let mut digest = Sha256::new();
    let mut total = 0;
    for id in input
        .clone()
        .evaluate(repo.as_ref())
        .map_err(snapshot_err)?
        .iter_blocking()
    {
        digest.update(id.map_err(snapshot_err)?.as_bytes());
        total += 1;
    }
    if total == 0 {
        return Err(mutation_err("The bisect range is empty."));
    }
    let fingerprint = format!("{:x}", digest.finalize());
    let checkpoint = if let Some(saved) = resume {
        if saved.fingerprint != fingerprint || saved.answers.len() > total {
            return Err(BackendError::StalePreview);
        }
        saved.clone()
    } else {
        Checkpoint {
            operation: repo.op_id().hex(),
            fingerprint,
            range: range.clone(),
            answers: Vec::new(),
        }
    };
    let settings =
        TreeStateSettings::try_from_user_settings(workspace.settings()).map_err(snapshot_err)?;
    let history = Arc::new(History {
        repo,
        input,
        settings,
        total,
    });
    history.search(checkpoint, true)
}

impl History {
    fn revision(&self, c: &Commit) -> Revision {
        let title = c
            .description()
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(240)
            .collect();
        Revision {
            commit: c.id().hex(),
            change: display_id(self.repo.as_ref(), c),
            title,
            conflict: c.has_conflict(),
        }
    }

    fn search(
        self: &Arc<Self>,
        checkpoint: Checkpoint,
        replay: bool,
    ) -> Result<Search, BackendError> {
        let mut b =
            pollster::block_on(Bisector::new(self.repo.as_ref(), self.input.clone(), false))
                .map_err(snapshot_err)?;
        for (id, mark) in &checkpoint.answers {
            if replay {
                // A checkpoint is user-editable. Never feed unexpected
                // commits to Bisector::mark, which assumes a valid step.
                let next = pollster::block_on(b.next_step()).map_err(snapshot_err)?;
                if !matches!(next,NextStep::Evaluate(c) if c.id().hex()==*id) {
                    return Err(BackendError::StalePreview);
                }
            }
            let id = CommitId::try_from_hex(id).ok_or(BackendError::StalePreview)?;
            b.mark(
                id,
                match mark {
                    Mark::Good => Evaluation::Good,
                    Mark::Bad => Evaluation::Bad,
                    Mark::Skip => Evaluation::Skip,
                },
            );
        }
        let revisions = |commits: Vec<Commit>| commits.iter().map(|c| self.revision(c)).collect();
        let step = match pollster::block_on(b.next_step()).map_err(snapshot_err)? {
            NextStep::Evaluate(commit) => {
                let remaining = pollster::block_on(b.remaining_revset())
                    .map_err(snapshot_err)?
                    .iter_blocking()
                    .try_fold(0, |n, id| id.map(|_| n + 1))
                    .map_err(snapshot_err)?;
                Step::Test {
                    candidate: self.revision(&commit),
                    remaining,
                }
            }
            NextStep::Done(BisectionResult::Found(commits)) => Step::Done {
                bad: revisions(commits),
                uncertain: vec![],
            },
            NextStep::Done(BisectionResult::FoundDespiteSkips {
                bad_commits,
                possibly_bad,
            }) => Step::Done {
                bad: revisions(bad_commits),
                uncertain: revisions(possibly_bad),
            },
            NextStep::Done(BisectionResult::Indeterminate) => Step::Done {
                bad: vec![],
                uncertain: vec![],
            },
            _ => return Err(mutation_err("The bisect range could not be evaluated.")),
        };
        Ok(Search {
            history: self.clone(),
            checkpoint,
            step,
        })
    }
}

impl Search {
    pub fn total(&self) -> usize {
        self.history.total
    }
    pub fn step(&self) -> &Step {
        &self.step
    }
    pub fn checkpoint(&self) -> &Checkpoint {
        &self.checkpoint
    }
    pub fn current(&self) -> Option<&Revision> {
        match &self.step {
            Step::Test { candidate, .. } => Some(candidate),
            _ => None,
        }
    }

    pub fn mark(&self, commit: &str, mark: Mark) -> Result<Self, BackendError> {
        if self.current().is_none_or(|c| c.commit != commit) {
            return Err(BackendError::StalePreview);
        }
        let mut checkpoint = self.checkpoint.clone();
        checkpoint.answers.push((commit.to_owned(), mark));
        self.history.search(checkpoint, false)
    }

    pub fn back(&self) -> Result<Self, BackendError> {
        let mut checkpoint = self.checkpoint.clone();
        checkpoint
            .answers
            .pop()
            .ok_or_else(|| mutation_err("No earlier step."))?;
        self.history.search(checkpoint, false)
    }

    /// A clean tree with jj's materialization of modes, symlinks, line
    /// endings and conflict markers. No repository metadata is copied.
    pub fn checkout(&self) -> Result<Checkout, BackendError> {
        let candidate = self
            .current()
            .ok_or_else(|| mutation_err("The search is finished."))?;
        let id = CommitId::try_from_hex(&candidate.commit).ok_or(BackendError::StalePreview)?;
        let store = self.history.repo.store();
        let commit = store.get_commit(&id).map_err(snapshot_err)?;
        let folder = tempfile::Builder::new()
            .prefix("jiji-bisect-")
            .tempdir()
            .map_err(mutation_err)?;
        let state = tempfile::tempdir().map_err(mutation_err)?;
        let mut tree = TreeState::init_without_saving(
            store.clone(),
            folder.path().to_owned(),
            state.path().to_owned(),
            &self.history.settings,
        );
        let stats = pollster::block_on(tree.check_out(&commit.tree())).map_err(mutation_err)?;
        if stats.skipped_files != 0 {
            return Err(mutation_err(
                "The test checkout would be incomplete. Skip this revision.",
            ));
        }
        Ok(Checkout {
            commit: candidate.commit.clone(),
            folder: Some(folder),
            keep: Default::default(),
        })
    }
}
