//! One desktop watch at a time. Closing its tab detaches the worker,
//! preserving the last nonterminal state for an explicit resume.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use jiji_forge::{
    read_autoland_records, run_autoland, AutoLandConfig, AutoLandPhase, AutoLandRecord,
    AutoLandState, AutoLandStatus, LandPlan, StopSignal,
};

use super::forge::{OpenPrs, Preview};
use super::{CommandError, Host, HostEvent, HostResult};

pub enum Watch {
    Queue(Box<Preview<LandPlan>>),
    Resume(Box<AutoLandRecord>),
}

struct Job {
    stop: StopSignal,
    repo_path: String,
    head_bookmark: String,
    detached: AtomicBool,
}

impl Job {
    fn persist(&self, phase: &AutoLandPhase) -> bool {
        // Closing a tab interrupts a wait. A round that actually finished
        // still needs its verdict on disk.
        !matches!(phase, AutoLandPhase::Stopped) || !self.detached.load(Ordering::SeqCst)
    }
}

pub struct AutoLandHost {
    job: Mutex<Weak<Job>>,
    closed: AtomicBool,
}

impl AutoLandHost {
    pub fn new() -> Self {
        Self {
            job: Mutex::default(),
            closed: AtomicBool::new(false),
        }
    }

    // The starter and then the worker own the job. A failed start frees
    // the slot automatically. Focus and Stop never wait on disk or a fetch.
    fn reserve(&self, path: &str, head: &str) -> HostResult<Arc<Job>> {
        let mut slot = self.job.lock().expect("auto-land job lock poisoned");
        if self.closed.load(Ordering::Acquire) {
            return Err(CommandError::new(
                "window_closed",
                "This window has closed.",
            ));
        }
        if let Some(job) = slot.upgrade() {
            return Err(CommandError::new(
                "autoland_running",
                format!(
                    "Auto-land is watching “{}”. Stop it before queueing another stack.",
                    job.head_bookmark
                ),
            ));
        }
        let job = Arc::new(Job {
            stop: StopSignal::new(),
            repo_path: path.into(),
            head_bookmark: head.into(),
            detached: AtomicBool::new(false),
        });
        *slot = Arc::downgrade(&job);
        Ok(job)
    }

    fn active(&self) -> Option<Arc<Job>> {
        self.job
            .lock()
            .expect("auto-land job lock poisoned")
            .upgrade()
    }

    /// A closed window cannot leave an unattended worker merging
    /// requests or accept a start that reached its thread late.
    pub fn detach_window(&self) {
        self.closed.store(true, Ordering::Release);
        if let Some(job) = self.active() {
            job.detached.store(true, Ordering::SeqCst);
            job.stop.stop();
        }
    }

    pub fn detach_for(&self, repo_path: &str) {
        if let Some(job) = self.active().filter(|j| j.repo_path == repo_path) {
            job.detached.store(true, Ordering::SeqCst);
            job.stop.stop();
        }
    }

    pub fn poke_active(&self) {
        if let Some(job) = self.active() {
            job.stop.nudge();
        }
    }

    fn statuses(&self, records: Vec<AutoLandRecord>) -> Vec<AutoLandStatus> {
        statuses(
            records,
            self.active()
                .as_deref()
                .map(|job| (job.repo_path.as_str(), job.head_bookmark.as_str())),
        )
    }
}

fn statuses(records: Vec<AutoLandRecord>, live: Option<(&str, &str)>) -> Vec<AutoLandStatus> {
    records
        .into_iter()
        .map(|record| AutoLandStatus {
            live: !record.state.phase.is_terminal()
                && live.is_some_and(|(repo, head)| record.is_for(repo, head)),
            record,
        })
        .collect()
}

fn store_error(err: std::io::Error) -> CommandError {
    CommandError::new(
        "autoland_store",
        format!("Cannot update saved auto-land jobs. {err}"),
    )
}

impl Host {
    pub fn autoland_start(self: &Arc<Self>, repo_path: &str, request: Watch) -> HostResult<()> {
        let head = match &request {
            Watch::Queue(plan) => &plan.head_bookmark,
            Watch::Resume(record) => &record.state.head_bookmark,
        };
        let job = self.autoland.reserve(repo_path, head)?;
        let lock = self.workflow_lock(repo_path)?;
        let record_path = self.autoland_path();
        let mut initial = match request {
            Watch::Queue(preview) => preview.queued(self, repo_path)?,
            Watch::Resume(saved) => {
                // A CLI watch may have changed the job or enabled bypass since
                // the user read the card. Never substitute its new rules.
                if saved.repo_path != repo_path
                    || matches!(saved.state.phase, AutoLandPhase::Done)
                    || !read_autoland_records(&record_path)
                        .map_err(store_error)?
                        .contains(&saved)
                {
                    return Err(CommandError::new(
                        "stale_watch",
                        "The saved job changed. Check its latest progress before resuming.",
                    ));
                }
                self.refresh_snapshot(repo_path)?;
                AutoLandState::resumed(saved.state)
            }
        };

        let (repo, client) = self.forge_client(repo_path)?;
        initial.pin_repo(&repo)?;
        let config = AutoLandConfig::for_watch(&lock, &job.head_bookmark)?;
        let records =
            AutoLandRecord::publish(&record_path, repo_path, &initial).map_err(store_error)?;
        // Deliver all phases in order on the same channel, including a
        // first round that finishes before the start request returns.
        self.emit(HostEvent::AutoLand(self.autoland.statuses(records)));

        drop(lock);
        let host = Arc::clone(self);
        std::thread::spawn(move || {
            let repo_path = &job.repo_path;
            let vcs = host.vcs(repo_path);
            let forge = client.land(&repo);
            let prs = OpenPrs {
                client: &*client,
                repo: &repo,
            };
            let mut failed = false;
            let mut publish = |state: &AutoLandState| {
                if failed {
                    return;
                }
                let terminal = state.phase.is_terminal();
                let save = if !job.persist(&state.phase) {
                    read_autoland_records(&record_path)
                } else {
                    AutoLandRecord::publish(&record_path, repo_path, state)
                };
                let records = match save {
                    Ok(records) => records,
                    Err(err) => {
                        failed = true;
                        job.stop.stop();
                        host.emit(HostEvent::AutoLandError(
                            repo_path.clone(),
                            store_error(err),
                        ));
                        read_autoland_records(&record_path).unwrap_or_default()
                    }
                };
                let live = (!terminal && !failed)
                    .then_some((repo_path.as_str(), job.head_bookmark.as_str()));
                host.emit(HostEvent::AutoLand(statuses(records, live)));
            };
            run_autoland(
                &repo,
                initial,
                &vcs,
                &*forge,
                &prs,
                &config,
                &job.stop,
                &mut publish,
            );
        });
        Ok(())
    }

    /// Ask the active job to stop. The definitive `stopped` phase arrives
    /// on the event once the job actually winds down.
    pub fn autoland_stop(&self) {
        if let Some(job) = self.autoland.active() {
            job.stop.stop();
        }
    }

    pub fn autoland_state(&self) -> Vec<AutoLandStatus> {
        self.autoland
            .statuses(read_autoland_records(&self.autoland_path()).unwrap_or_default())
    }

    pub fn autoland_dismiss(&self, record: &AutoLandRecord) -> HostResult<Vec<AutoLandStatus>> {
        // A finished card only needs the store's exact-record check. An
        // interrupted one could still be running in the CLI between polls.
        let _watch = if record.state.phase.is_terminal() {
            None
        } else {
            let lock = self.workflow_lock(&record.repo_path)?;
            Some(AutoLandConfig::for_watch(
                &lock,
                &record.state.head_bookmark,
            )?)
        };
        let records = record.dismiss(&self.autoland_path()).map_err(store_error)?;
        Ok(self.autoland.statuses(records))
    }
}

#[test]
fn closing_a_tab_only_suppresses_the_interrupted_stop() {
    let host = AutoLandHost::new();
    let job = host.reserve("repo", "head").unwrap();
    assert!(host.reserve("other", "branch").is_err());
    host.detach_for("other");
    assert!(!job.stop.is_stopped());
    assert!(job.persist(&AutoLandPhase::Stopped));
    host.detach_for("repo");
    assert!(job.stop.is_stopped());
    assert!(!job.persist(&AutoLandPhase::Stopped));
    assert!(job.persist(&AutoLandPhase::Done));
    assert!(job.persist(&AutoLandPhase::Failed {
        message: "error".into()
    }));
    drop(job);
    assert!(host.reserve("other", "branch").is_ok());
}

#[test]
fn closing_a_window_interrupts_its_watch_and_prevents_a_late_start() {
    let host = AutoLandHost::new();
    let job = host.reserve("repo", "head").unwrap();
    host.detach_window();
    assert!(job.stop.is_stopped());
    assert!(!job.persist(&AutoLandPhase::Stopped));
    assert!(job.persist(&AutoLandPhase::Done));
    drop(job);
    assert!(host.reserve("repo", "head").is_err());
}
