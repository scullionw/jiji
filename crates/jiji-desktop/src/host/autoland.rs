//! One desktop watch at a time. Closing its tab detaches the worker,
//! preserving the last nonterminal state for an explicit resume.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use jiji_forge::{
    read_autoland_records, run_autoland, AutoLandConfig, AutoLandPhase, AutoLandRecord,
    AutoLandState, AutoLandStatus, LandOptions, MutationLock, StopSignal,
};

use super::forge::{HostVcs, OpenPrs};
use super::{CommandError, Host, HostEvent, HostResult};

pub enum Watch {
    Queue(String, LandOptions),
    Resume(Box<AutoLandRecord>),
}

/// The active job's handles.
struct Job {
    stop: Arc<StopSignal>,
    thread: JoinHandle<()>,
    repo_path: String,
    head_bookmark: String,
    /// Set when the job is stopped because its repo's tab closed: terminal
    /// publishes after this stay off the record.
    detached: Arc<AtomicBool>,
}

pub struct AutoLandHost {
    job: Mutex<Option<Job>>,
}

impl AutoLandHost {
    pub fn new() -> Self {
        Self {
            job: Mutex::new(None),
        }
    }

    /// Detach the live job driving `repo_path` (its tab is closing). Jobs
    /// for other repos are left alone.
    pub fn detach_for(&self, repo_path: &str) {
        if let Some(job) = self
            .job
            .lock()
            .expect("auto-land job lock poisoned")
            .as_ref()
        {
            if job.repo_path == repo_path {
                job.detached.store(true, Ordering::SeqCst);
                job.stop.stop();
            }
        }
    }

    /// Ask the active job to poll now instead of waiting out the rest of
    /// its interval — called when the window regains focus.
    pub fn poke_active(&self) {
        if let Some(job) = self
            .job
            .lock()
            .expect("auto-land job lock poisoned")
            .as_ref()
        {
            if !job.thread.is_finished() {
                job.stop.nudge();
            }
        }
    }

    fn statuses(&self, records: Vec<AutoLandRecord>) -> Vec<AutoLandStatus> {
        let slot = self.job.lock().expect("auto-land job lock poisoned");
        let live = slot.as_ref().filter(|job| !job.thread.is_finished());
        statuses(
            records,
            live.map(|job| (job.repo_path.as_str(), job.head_bookmark.as_str())),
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
    fn autoland_lock(&self, path: &str) -> HostResult<MutationLock> {
        self.require_open(path)?;
        // The demo backend never writes into a real workspace.
        Ok(
            if self.snapshot_for(path).is_some_and(|s| s.backend == "mock") {
                MutationLock::in_dir(&self.data_dir)?
            } else {
                MutationLock::acquire(std::path::Path::new(path))?
            },
        )
    }

    pub fn autoland_start(self: &Arc<Self>, repo_path: &str, request: Watch) -> HostResult<()> {
        let mut slot = self
            .autoland
            .job
            .lock()
            .expect("auto-land job lock poisoned");
        if let Some(job) = slot.as_ref() {
            if !job.thread.is_finished() {
                let running = job.head_bookmark.clone();
                return Err(CommandError::new(
                    "autoland_running",
                    format!(
                        "An auto-land job for \u{201c}{running}\u{201d} is already running — \
                         stop it before queueing another stack"
                    ),
                ));
            }
        }
        // Build the forge context up front so connection problems refuse
        // the queueing instead of parking a just-started job.
        let lock = self.autoland_lock(repo_path)?;
        let (repo, client) = self.forge_client(repo_path)?;

        let record_path = self.autoland_path();
        let initial = match request {
            Watch::Queue(head, options) => AutoLandState {
                options,
                ..AutoLandState::queued(&head)
            },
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
                AutoLandState::resumed(saved.state)
            }
        };

        let stop = Arc::new(StopSignal::new());
        let detached = Arc::new(AtomicBool::new(false));
        let head_bookmark = initial.head_bookmark.clone();
        let records =
            AutoLandRecord::publish(&record_path, repo_path, &initial).map_err(store_error)?;
        // Deliver all phases in order on the same channel, including a
        // first round that finishes before the start request returns.
        self.emit(HostEvent::AutoLand(statuses(
            records,
            Some((repo_path, &head_bookmark)),
        )));

        let thread = {
            let host = Arc::clone(self);
            let stop = Arc::clone(&stop);
            let detached = Arc::clone(&detached);
            let repo_path = repo_path.to_owned();
            let head_bookmark = head_bookmark.to_owned();
            std::thread::spawn(move || {
                let _lock = lock;
                let vcs = HostVcs {
                    host: &host,
                    repo_path: repo_path.clone(),
                };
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
                    let save = if terminal && detached.load(Ordering::SeqCst) {
                        read_autoland_records(&record_path)
                    } else {
                        AutoLandRecord::publish(&record_path, &repo_path, state)
                    };
                    let records = match save {
                        Ok(records) => records,
                        Err(err) => {
                            failed = true;
                            stop.stop();
                            host.emit(HostEvent::AutoLandError(
                                repo_path.clone(),
                                store_error(err),
                            ));
                            read_autoland_records(&record_path).unwrap_or_default()
                        }
                    };
                    let live = (!terminal && !failed)
                        .then_some((repo_path.as_str(), head_bookmark.as_str()));
                    host.emit(HostEvent::AutoLand(statuses(records, live)));
                };
                run_autoland(
                    &repo,
                    initial,
                    &vcs,
                    &*forge,
                    &prs,
                    &AutoLandConfig::default(),
                    &stop,
                    &mut publish,
                );
            })
        };
        *slot = Some(Job {
            stop,
            thread,
            repo_path: repo_path.to_owned(),
            head_bookmark,
            detached,
        });
        Ok(())
    }

    /// Ask the active job to stop. The definitive `stopped` phase arrives
    /// on the event once the job actually winds down.
    pub fn autoland_stop(&self) {
        if let Some(job) = self
            .autoland
            .job
            .lock()
            .expect("auto-land job lock poisoned")
            .as_ref()
        {
            job.stop.stop();
        }
    }

    pub fn autoland_state(&self) -> Vec<AutoLandStatus> {
        self.autoland
            .statuses(read_autoland_records(&self.autoland_path()).unwrap_or_default())
    }

    pub fn autoland_dismiss(&self, record: &AutoLandRecord) -> HostResult<Vec<AutoLandStatus>> {
        let _lock = self.autoland_lock(&record.repo_path)?;
        let records = record.dismiss(&self.autoland_path()).map_err(store_error)?;
        Ok(self.autoland.statuses(records))
    }
}
