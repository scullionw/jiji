//! The forge connection, the background upstream check and the auto-land
//! jobs: shell-level state that follows the repo on screen.
//!
//! One source of truth for the connection and open-PR state, shared by
//! every surface that renders it (Publish's connection cards, the
//! workbench's PR badges). The fetch cadence: repo open (or its remotes
//! changing), ⌘R, connection changes — and the upstream check, which
//! refreshes PR state on the same rhythm as its `jj git fetch`.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{Context, Task};
use jiji_core::snapshot::GitRemote;
use jiji_forge::{AutoLandStatus, ForgeStatus, RepoPrState};

use super::{AppModel, Breadcrumb, Overlay};
use crate::host::HostResult;
use crate::store::{now_ms, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum ForgePhase {
    #[default]
    Idle,
    Loading,
    Verifying,
    Ready,
}

/// A repo's remotes, as (name, url) pairs.
type RemotesKey = Vec<(String, String)>;
/// What a tab's forge state was when the screen last left it.
type Remembered = (ForgeStatus, Option<Arc<RepoPrState>>);

#[derive(Default)]
pub struct ForgeUi {
    pub status: Option<ForgeStatus>,
    pub phase: ForgePhase,
    /// Connection-level failure (status/verify); Publish renders it.
    pub error: Option<String>,
    /// Open-PR state of the detected repo; `None` until fetched.
    pub prs: Option<Arc<RepoPrState>>,
    /// PR-fetch failure: badges quietly stay absent, Publish names it.
    pub prs_error: Option<String>,
    pub prs_loading: bool,

    // Stale-response guards: only the newest sync/fetch may write back.
    sync_seq: u64,
    prs_seq: u64,
    remotes_key: Option<Option<Vec<GitRemote>>>,
    /// Connection and PR state remembered per remotes, so switching back
    /// to a tab restores its badges instantly instead of blanking and
    /// re-verifying on every switch.
    cache: HashMap<RemotesKey, Remembered>,
}

impl ForgeUi {
    /// PRs are worth fetching once a repo is detected and the token
    /// verified this session — "Connected as …" is earned, and badges ride
    /// on it.
    pub fn connection_ready(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.repo.is_some() && status.auth.login.is_some())
    }
}

fn cache_key(remotes: &[GitRemote]) -> Vec<(String, String)> {
    remotes
        .iter()
        .map(|remote| (remote.name.clone(), remote.url.clone()))
        .collect()
}

/// Cadence choices Settings offers; 0 turns background checks off (the
/// chip's manual Fetch now stays).
pub const UPSTREAM_INTERVALS: [(u32, &str); 4] = [(5, "5m"), (15, "15m"), (30, "30m"), (0, "Off")];

const DEFAULT_INTERVAL_MINUTES: u32 = 0;
/// The heartbeat that drives due-checks and ages the chip label.
const HEARTBEAT: Duration = Duration::from_secs(60);

/// One repo's check memory. `last_attempt` is the cadence gate (when a
/// check last *started*, success or not), kept separate from
/// `last_checked` so an unreachable remote retries on the interval instead
/// of every heartbeat.
#[derive(Default, Clone)]
struct UpstreamRecord {
    last_checked: Option<u64>,
    error: Option<String>,
    last_attempt: Option<Instant>,
    seq: u64,
    report: Option<BranchReport>,
}

#[derive(Clone, Default)]
pub struct BranchReport {
    pub count: usize,
    pub detail: String,
}

impl BranchReport {
    fn from_checks(checks: Vec<jiji_core::snapshot::RemoteCheck>) -> Self {
        let mut count = 0;
        let mut lines = Vec::new();
        for check in checks {
            count += check.changes();
            lines.push(format!(
                "{} · {} new, {} moved, {} deleted",
                check.remote,
                check.added.len(),
                check.moved.len(),
                check.removed.len()
            ));
            for (sign, branches) in [("+", check.added), ("~", check.moved), ("−", check.removed)]
            {
                for branch in branches.iter().take(4) {
                    lines.push(format!("  {sign} {branch}"));
                }
                if branches.len() > 4 {
                    lines.push(format!("  … and {} more", branches.len() - 4));
                }
            }
        }
        Self {
            count,
            detail: lines.join("\n"),
        }
    }
}

pub struct UpstreamUi {
    pub check_only: bool,
    pub report: Option<BranchReport>,
    offline: bool,
    pub checking: bool,
    /// When the last *successful* check completed (unix ms).
    pub last_checked: Option<u64>,
    /// The last check's failure, cleared by the next success.
    pub error: Option<String>,
    /// Heartbeat-updated clock the chip ages its label against.
    pub now: u64,
    /// Background checks run this far apart (minutes); 0 is off.
    pub interval_minutes: u32,
    records: HashMap<String, UpstreamRecord>,
    repo: Option<String>,
    seq: u64,
}

impl UpstreamUi {
    /// An offline run's checks are off for the run, the saved choice
    /// untouched: `jj git fetch` would use the user's Git credentials.
    pub fn new(store: &Store, offline: bool) -> Self {
        let interval = if offline {
            0
        } else {
            store
                .pref::<u32>("upstream.interval")
                .filter(|minutes| UPSTREAM_INTERVALS.iter().any(|(m, _)| m == minutes))
                .unwrap_or(DEFAULT_INTERVAL_MINUTES)
        };
        Self {
            // A previously saved cadence keeps its original fetch behavior.
            check_only: store
                .pref::<bool>("upstream.check-only")
                .unwrap_or(interval == 0),
            report: None,
            offline,
            checking: false,
            last_checked: None,
            error: None,
            now: now_ms(),
            interval_minutes: interval,
            records: HashMap::new(),
            repo: None,
            seq: 0,
        }
    }
}

#[derive(Default)]
pub struct AutoLandUi {
    /// Every job status as last published; terminal and interrupted
    /// records stay until dismissed. At most one is live.
    pub jobs: Vec<AutoLandStatus>,
    /// A stop was requested and the definitive stopped phase is pending.
    pub stopping: bool,
}

impl AppModel {
    pub fn open_feedback(&mut self, number: u64, cx: &mut Context<Self>) {
        self.overlay = Some(Overlay::Feedback(number));
        cx.notify();
    }

    // ── Forge connection ──

    /// Re-derive the connection when the on-screen repo's remotes change
    /// (open, tab switch, remote edits). Keyed on the remotes, so snapshot
    /// refreshes that leave them alone cost nothing.
    pub fn auto_prs(&self) -> bool {
        self.store
            .pref::<bool>("forge.auto")
            .unwrap_or_else(|| self.host.forge.api.fixture())
    }

    pub fn set_auto_prs(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.store.set_pref("forge.auto", &enabled);
        self.change_connection_policy(cx);
        super::windows::others(cx, Self::change_connection_policy);
    }

    fn change_connection_policy(&mut self, cx: &mut Context<Self>) {
        self.forge.cache.clear();
        if let Some(remotes) = self.forge.remotes_key.take() {
            self.sync_forge_connection(remotes, cx);
        }
        cx.notify();
    }

    /// A direct request from Publish or the palette. Permission to use
    /// the saved login here does not change other repositories' settings.
    pub fn connect_forge(&mut self, cx: &mut Context<Self>) {
        if let Some(remotes) = self.forge.remotes_key.take() {
            self.sync_connection(remotes, true, cx);
        }
    }

    pub(super) fn sync_forge_connection(
        &mut self,
        remotes: Option<Vec<GitRemote>>,
        cx: &mut Context<Self>,
    ) {
        self.sync_connection(remotes, self.auto_prs(), cx);
    }

    fn sync_connection(
        &mut self,
        remotes: Option<Vec<GitRemote>>,
        connect: bool,
        cx: &mut Context<Self>,
    ) {
        if self.forge.remotes_key.as_ref() == Some(&remotes) {
            return;
        }
        // An unverified or rejected token needs discovery again on return.
        if let (Some(Some(previous)), Some(status)) =
            (self.forge.remotes_key.take(), self.forge.status.take())
        {
            if self.forge.phase == ForgePhase::Ready
                && self.forge.error.is_none()
                && (status.auth.source.is_none() || status.auth.login.is_some())
            {
                self.forge
                    .cache
                    .insert(cache_key(&previous), (status, self.forge.prs.take()));
            }
        }
        if matches!(self.overlay, Some(Overlay::Feedback(_))) {
            self.overlay = None;
        }
        self.forge.remotes_key = Some(remotes.clone());
        self.forge.sync_seq += 1;
        self.forge.prs_seq += 1; // orphan any in-flight PR fetch for the previous repo
        let seq = self.forge.sync_seq;
        self.forge.prs = None;
        self.forge.prs_error = None;
        self.forge.prs_loading = false;
        self.forge.error = None;
        cx.notify();
        let Some(remotes) = remotes else {
            // No open repo: back to the blank slate.
            self.forge.phase = ForgePhase::Idle;
            return;
        };
        if !connect {
            // Detection uses the sanitized remote names and URLs already
            // in the snapshot. No keychain, gh process or API call.
            let repo = jiji_forge::detect_forge_repo(
                remotes.iter().map(|r| (r.name.as_str(), r.url.as_str())),
            );
            self.forge.status = Some(ForgeStatus {
                repo,
                auth: jiji_forge::ForgeAuth {
                    source: None,
                    login: None,
                },
            });
            self.forge.phase = ForgePhase::Ready;
            return;
        }
        // A repo seen this session comes back as it left, then re-fetches
        // PRs quietly so badges stay honest.
        if let Some((status, prs)) = self.forge.cache.remove(&cache_key(&remotes)) {
            self.forge.status = Some(status);
            self.forge.prs = prs;
            self.forge.phase = ForgePhase::Ready;
            self.refresh_forge_prs(cx);
            return;
        }
        let Some(path) = self.repo_path() else {
            return;
        };
        self.forge.phase = ForgePhase::Loading;
        let status = self.bg(cx, {
            let path = path.clone();
            move |host| host.forge_status(&path)
        });
        cx.spawn(async move |this, cx| {
            let status = status.await;
            // A token without a session-verified login: check it against
            // the API once so "Connected as …" is earned, not assumed.
            let verify = this.update(cx, |this, cx| {
                if this.forge.sync_seq != seq {
                    return None;
                }
                match status {
                    Ok(status) => {
                        let unverified =
                            status.auth.source.is_some() && status.auth.login.is_none();
                        this.forge.status = Some(status);
                        if unverified {
                            this.forge.phase = ForgePhase::Verifying;
                            cx.notify();
                            return Some(this.bg(cx, move |host| host.forge_verify(&path)));
                        }
                        this.forge.phase = ForgePhase::Ready;
                        this.refresh_forge_prs(cx);
                    }
                    Err(error) => {
                        this.forge.error = Some(error.message);
                        this.forge.phase = ForgePhase::Ready;
                    }
                }
                cx.notify();
                None
            });
            let Ok(Some(verify)) = verify else {
                return;
            };
            let verified = verify.await;
            let _ = this.update(cx, |this, cx| {
                if this.forge.sync_seq != seq {
                    return;
                }
                match verified {
                    Ok(status) => this.forge.status = Some(status),
                    Err(error) => this.forge.error = Some(error.message),
                }
                this.forge.phase = ForgePhase::Ready;
                this.refresh_forge_prs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Fetch the open-PR state badges and publish surfaces render (open,
    /// ⌘R, connect, and every upstream check); a no-op without a ready
    /// connection.
    pub fn refresh_forge_prs(&mut self, cx: &mut Context<Self>) {
        if !self.forge.connection_ready() {
            return;
        }
        let Some(path) = self.repo_path() else {
            return;
        };
        self.forge.prs_seq += 1;
        let seq = self.forge.prs_seq;
        self.forge.prs_loading = true;
        cx.notify();
        let fetched = self.bg(cx, move |host| host.forge_prs(&path));
        cx.spawn(async move |this, cx| {
            let result = fetched.await;
            let _ = this.update(cx, |this, cx| {
                if this.forge.prs_seq != seq {
                    return;
                }
                match result {
                    Ok((status, prs)) => {
                        this.forge.status = Some(status);
                        // An unchanged answer keeps its allocation, so
                        // views can tell by pointer.
                        let same = this.forge.prs.as_deref() == Some(&prs);
                        if !same {
                            this.forge.prs = Some(Arc::new(prs));
                        }
                        this.forge.prs_error = None;
                    }
                    Err(error) if matches!(error.code.as_str(), "no_token" | "auth_failed") => {
                        this.forge.cache.clear();
                        this.forge.prs = None;
                        this.forge.prs_error = None;
                        this.forge.error = Some(error.message);
                        if let Some(status) = &mut this.forge.status {
                            status.auth.login = None;
                            if error.code == "no_token" {
                                status.auth.source = None;
                            }
                        }
                    }
                    Err(error) => this.forge.prs_error = Some(error.message),
                }
                this.forge.prs_loading = false;
                cx.notify();
            });
        })
        .detach();
    }

    /// After a credential change, discover the connection for the tab
    /// that's on screen now. An env or gh token may take over on logout.
    pub fn set_forge_token(
        &mut self,
        token: Option<String>,
        cx: &mut Context<Self>,
    ) -> Task<HostResult<()>> {
        let Some(path) = self.repo_path() else {
            return Task::ready(Err(super::no_repo_open()));
        };
        let sign_in = token.is_some();
        let target = path.clone();
        let expected = self
            .forge
            .status
            .as_ref()
            .and_then(|state| state.repo.clone());
        let changed = self.bg(cx, move |host| match token {
            Some(token) => host.forge_login(&path, expected.as_ref(), &token),
            None => host.forge_logout(&path, expected.as_ref()),
        });
        cx.spawn(async move |this, cx| {
            changed.await?;
            let _ = this.update(cx, |this, cx| {
                super::windows::others(cx, Self::change_connection_policy);
                this.forge.cache.clear();
                if let Some(remotes) = this.forge.remotes_key.take() {
                    let connect = this.auto_prs()
                        || (sign_in && this.repo_path().as_deref() == Some(&target));
                    this.sync_connection(remotes, connect, cx);
                }
            });
            Ok(())
        })
    }

    // ── GitHub stacks ──

    /// Whether a publish links a new stack as a GitHub stack without
    /// being asked. The `jiji` command reads the same preference from the
    /// same file (`jiji_forge::prefs`), so the two publish alike.
    pub fn link_new_stacks(&self) -> bool {
        self.store.flag(jiji_forge::prefs::LINK_NEW_STACKS)
    }

    pub fn set_link_new_stacks(&mut self, on: bool, cx: &mut Context<Self>) {
        self.store.set_pref(jiji_forge::prefs::LINK_NEW_STACKS, &on);
        cx.notify();
    }

    // ── Upstream checks ──

    pub fn set_upstream_interval(&mut self, minutes: u32, cx: &mut Context<Self>) {
        if self.upstream.offline {
            return;
        }
        self.upstream.interval_minutes = minutes;
        self.store.set_pref("upstream.interval", &minutes);
        self.store
            .set_pref("upstream.check-only", &self.upstream.check_only);
        super::windows::others(cx, Self::reload_upstream_policy);
        cx.notify();
    }

    pub fn set_check_only(&mut self, check_only: bool, cx: &mut Context<Self>) {
        self.upstream.check_only = check_only;
        self.store.set_pref("upstream.check-only", &check_only);
        super::windows::others(cx, Self::reload_upstream_policy);
        cx.notify();
    }

    fn reload_upstream_policy(&mut self, cx: &mut Context<Self>) {
        let configured = UpstreamUi::new(&self.store, self.upstream.offline);
        self.upstream.interval_minutes = configured.interval_minutes;
        self.upstream.check_only = configured.check_only;
        cx.notify();
    }

    /// Follow the repo on screen: a different repo (or none) swaps in its
    /// own check memory, and a repo never checked before gets its first
    /// check right away.
    pub(super) fn sync_upstream_repo(
        &mut self,
        path: Option<String>,
        has_remotes: bool,
        cx: &mut Context<Self>,
    ) {
        if path == self.upstream.repo {
            return;
        }
        self.upstream.repo = path.clone();
        self.upstream.seq += 1; // orphan any in-flight check's shell-state writes
        let record = path.as_ref().map(|path| {
            self.upstream
                .records
                .entry(path.clone())
                .or_default()
                .clone()
        });
        self.upstream.checking = false;
        self.upstream.last_checked = record.as_ref().and_then(|r| r.last_checked);
        self.upstream.error = record.as_ref().and_then(|r| r.error.clone());
        self.upstream.report = record.as_ref().and_then(|r| r.report.clone());
        // Off means no unrequested fetches at all — not even the
        // open-check.
        let never_tried = record.is_some_and(|record| record.last_attempt.is_none());
        if path.is_some() && has_remotes && self.upstream.interval_minutes != 0 && never_tried {
            self.check_upstream(false, cx);
        }
    }

    /// One upstream check: fetch from the default remotes, then refresh
    /// the PR state on the same rhythm. `breadcrumb` is the manual
    /// Fetch-now flavor — the recorded operation lands in the status bar
    /// like any other mutation (background ticks stay silent). Results
    /// always land on the repo's own record; the shell chip only follows
    /// while that repo still owns the screen.
    pub fn check_upstream(&mut self, breadcrumb: bool, cx: &mut Context<Self>) {
        self.read_remote(breadcrumb, !breadcrumb && self.upstream.check_only, cx);
    }

    pub fn check_branches(&mut self, cx: &mut Context<Self>) {
        self.read_remote(false, true, cx);
    }

    fn read_remote(&mut self, breadcrumb: bool, check_only: bool, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot() else {
            return;
        };
        if snapshot.git_remotes.is_empty() || self.upstream.checking {
            return;
        }
        let path = snapshot.repo_path.clone();
        self.upstream.seq += 1;
        let seq = self.upstream.seq;
        self.upstream.checking = true;
        let record = self.upstream.records.entry(path.clone()).or_default();
        record.last_attempt = Some(Instant::now());
        record.seq = seq;
        cx.notify();
        let fetched = self.bg(cx, {
            let path = path.clone();
            move |host| {
                if check_only {
                    host.require_open(&path)?;
                    host.backend_for(&path)
                        .check_remotes(std::path::Path::new(&path), None)
                        .map(|checks| (None, Some(BranchReport::from_checks(checks))))
                        .map_err(crate::host::CommandError::from)
                } else {
                    host.mutate(&path, |backend, path| backend.git_fetch(path, None))
                        .map(|op| (Some(op), None))
                }
            }
        });
        cx.spawn(async move |this, cx| {
            let result = fetched.await;
            let _ = this.update(cx, |this, cx| {
                let on_screen = this.upstream.seq == seq;
                let record = this.upstream.records.entry(path.clone()).or_default();
                if record.seq != seq {
                    return;
                }
                match result {
                    Ok((outcome, report)) => {
                        record.report = report.clone();
                        let at = now_ms();
                        record.error = None;
                        record.last_checked = Some(at);
                        if !check_only {
                            if let Some(snapshot) = this.host.snapshot_for(&path) {
                                this.apply_snapshot(snapshot, cx);
                            }
                        }
                        if on_screen {
                            this.upstream.error = None;
                            this.upstream.last_checked = Some(at);
                            this.upstream.now = at;
                            this.upstream.report = report;
                            if let Some(outcome) =
                                outcome.filter(|o| breadcrumb && o.operation_id.is_some())
                            {
                                this.tab_mut().ui.last_mutation = Some(Breadcrumb {
                                    outcome,
                                    at: Instant::now(),
                                });
                            }
                        }
                    }
                    Err(error) => {
                        record.error = Some(error.message.clone());
                        if on_screen {
                            this.upstream.error = Some(error.message);
                        }
                    }
                }
                if on_screen {
                    this.upstream.checking = false;
                    if !check_only && (breadcrumb || this.auto_prs()) {
                        this.refresh_forge_prs(cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Start the background cadence. A one-minute heartbeat ages the chip
    /// label and starts a check whenever the on-screen repo's last attempt
    /// is a full interval old.
    pub(super) fn start_upstream_checks(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(HEARTBEAT).await;
            let alive = this.update(cx, |this, cx| {
                this.upstream.now = now_ms();
                cx.notify();
                let Some(snapshot) = this.snapshot() else {
                    return;
                };
                if snapshot.git_remotes.is_empty()
                    || this.upstream.checking
                    || this.upstream.interval_minutes == 0
                {
                    return;
                }
                let interval = Duration::from_secs(this.upstream.interval_minutes as u64 * 60);
                let due = this
                    .upstream
                    .records
                    .get(&snapshot.repo_path)
                    .and_then(|record| record.last_attempt)
                    .is_none_or(|at| at.elapsed() >= interval);
                if due {
                    this.check_upstream(false, cx);
                }
            });
            if alive.is_err() {
                break;
            }
        })
        .detach();
    }

    // ── Auto-land ──

    pub(super) fn set_autoland_jobs(
        &mut self,
        statuses: Vec<AutoLandStatus>,
        cx: &mut Context<Self>,
    ) {
        // The stop the flag was waiting on has landed once nothing is live.
        if !statuses.iter().any(|status| status.live) {
            self.autoland.stopping = false;
        }
        self.autoland.jobs = statuses;
        cx.notify();
    }

    pub fn start_autoland(
        &mut self,
        request: crate::host::autoland::Watch,
        cx: &mut Context<Self>,
    ) -> Task<HostResult<()>> {
        let Some(path) = self.repo_path() else {
            return Task::ready(Err(super::no_repo_open()));
        };
        self.bg(cx, move |host| host.autoland_start(&path, request))
    }

    /// Ask the live job to stop. It winds down at the next safe point and
    /// the stopped phase arrives on the event.
    pub fn stop_autoland(&mut self, cx: &mut Context<Self>) {
        self.autoland.stopping = self.autoland.jobs.iter().any(|status| status.live);
        self.host.autoland_stop();
        cx.notify();
    }

    pub fn dismiss_autoland(&mut self, status: &AutoLandStatus, cx: &mut Context<Self>) {
        if status.live {
            return;
        }
        let record = status.record.clone();
        let repo = record.repo_path.clone();
        let dismissed = self.bg(cx, move |host| host.autoland_dismiss(&record));
        cx.spawn(async move |this, cx| {
            let result = dismissed.await;
            let _ = this.update(cx, |this, cx| match result {
                Ok(statuses) => this.set_autoland_jobs(statuses, cx),
                Err(err) => this.set_error_for(&repo, Some(err), cx),
            });
        })
        .detach();
    }

    /// Pick up watches saved by the CLI while the window was away.
    pub fn window_activated(&mut self, cx: &mut Context<Self>) {
        self.host.autoland.poke_active();
        let seen = self.autoland.jobs.clone();
        let loaded = self.bg(cx, |host| host.autoland_state());
        cx.spawn(async move |this, cx| {
            let jobs = loaded.await;
            let _ = this.update(cx, |this, cx| {
                if jobs != seen && this.autoland.jobs == seen {
                    this.set_autoland_jobs(jobs, cx);
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::*;
    use crate::host::forge::Offline;
    use crate::host::Host;

    #[test]
    fn fresh_installs_are_manual_and_existing_cadences_keep_their_mode() {
        let dir = crate::testing::scratch("network-defaults");
        let mut store = Store::at(dir.join("data"));
        let first = UpstreamUi::new(&store, false);
        assert_eq!(first.interval_minutes, 0);
        assert!(first.check_only);
        store.set_pref("upstream.interval", &15u32);
        let existing = UpstreamUi::new(&store, false);
        assert_eq!(existing.interval_minutes, 15);
        assert!(!existing.check_only);
        store.set_pref("upstream.check-only", &true);
        assert!(UpstreamUi::new(&store, false).check_only);
    }

    #[gpui::test]
    fn disabled_pr_sync_detects_the_project_locally_and_prompts_for_a_login(
        cx: &mut TestAppContext,
    ) {
        let dir = crate::testing::scratch("no-auto-prs");
        let fixture = crate::testing::forge::Fixture::mock_stack();
        let (model, repo) = crate::testing::install_mock_over(&dir, fixture.boxed(), cx);
        model.update(cx, |m, cx| {
            m.set_auto_prs(false, cx);
            m.open_repo_at(repo, cx);
        });
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            let status = m.forge.status.as_ref().unwrap();
            assert!(status.repo.is_some());
            assert!(status.auth.source.is_none());
            assert!(m.forge.prs.is_none());
            m.connect_forge(cx);
        });
        cx.run_until_parked();
        model.update(cx, |m, cx| {
            assert!(m.forge.connection_ready());
            assert!(m.forge.prs.is_some());
            assert!(!m.auto_prs());
            m.set_auto_prs(false, cx);
            assert!(!m.forge.connection_ready());
            assert!(m.forge.prs.is_none());
        });
    }

    #[gpui::test]
    fn an_offline_run_asks_github_nothing_and_fetches_nothing_on_its_own(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("offline-run");
        let repo = dir.join("repo");
        std::fs::create_dir_all(repo.join(".jj")).unwrap();
        // The saved choice is a check every five minutes.
        let mut store = Store::at(dir.join("data"));
        store.set_pref("upstream.interval", &5u32);
        let model = cx.update(|cx| {
            crate::testing::bind(cx);
            let host = Host::with_backend(
                Box::new(jiji_core::MockBackend::default()),
                Box::new(Offline),
                dir.join("data"),
            );
            AppModel::install_over(host, store, "Menlo".into(), cx)
        });
        model.update(cx, |model, cx| model.open_paths(vec![repo.clone()], cx));
        cx.run_until_parked();
        model.read_with(cx, |model, _| {
            // The remote is still known for what it is; no token was
            // looked for, and nothing was fetched.
            let status = model.forge.status.clone().expect("the connection settled");
            assert!(status.repo.is_some());
            assert_eq!(status.auth.source, None);
            assert_eq!(model.forge.phase, ForgePhase::Ready);
            assert_eq!(model.upstream.interval_minutes, 0);
            assert_eq!(model.upstream.last_checked, None);
        });
        // A pasted token goes nowhere either.
        let connect = model.update(cx, |model, cx| {
            model.set_forge_token(Some("ghp_pasted".into()), cx)
        });
        cx.run_until_parked();
        let refused = cx.foreground_executor().block_test(connect).unwrap_err();
        assert_eq!(
            refused.message,
            "Could not reach GitHub: this run is offline (JIJI_OFFLINE=1)"
        );
        // The run's checks are off; the saved choice is not touched.
        let saved = Store::at(dir.join("data")).pref::<u32>("upstream.interval");
        assert_eq!(saved, Some(5));
    }

    #[gpui::test]
    fn leaving_during_verification_or_after_rejection_rechecks_on_return(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("auth-retry");
        let fixture = crate::testing::forge::Fixture::mock_stack();
        let (model, repo) = crate::testing::install_mock_over(&dir, fixture.boxed(), cx);
        model.update(cx, |m, cx| m.open_repo_at(repo, cx));
        cx.run_until_parked();
        for phase in [ForgePhase::Verifying, ForgePhase::Ready] {
            model.update(cx, |m, cx| {
                let id = m.active_id;
                let auth = &mut m.forge.status.as_mut().unwrap().auth;
                assert!(auth.source.is_some());
                auth.login = None;
                m.forge.phase = phase;
                m.forge.error = (phase == ForgePhase::Ready).then(|| "Token rejected".into());
                m.new_tab(cx);
                assert!(m.forge.cache.is_empty());
                m.activate_tab(id, cx);
            });
            cx.run_until_parked();
            model.read_with(cx, |m, _| {
                assert!(m.forge.connection_ready());
                assert!(m.forge.prs.is_some());
            });
        }
    }

    #[gpui::test]
    fn changing_credentials_during_a_tab_switch_refreshes_the_active_tab(cx: &mut TestAppContext) {
        let dir = crate::testing::scratch("auth-switch");
        let fixture = crate::testing::forge::Fixture::mock_stack();
        let (model, repo) = crate::testing::install_mock_over(&dir, fixture.boxed(), cx);
        model.update(cx, |model, cx| model.open_repo_at(repo.clone(), cx));
        cx.run_until_parked();
        let change = model.update(cx, |model, cx| {
            let change = model.set_forge_token(Some("fixture".into()), cx);
            model.new_tab(cx);
            change
        });
        cx.run_until_parked();
        cx.foreground_executor().block_test(change).unwrap();
        model.update(cx, |model, cx| {
            assert!(model.forge.status.is_none());
            assert!(model.forge.cache.is_empty());
            model.open_repo_at(repo, cx);
        });
        cx.run_until_parked();
        let logout = model.update(cx, |model, cx| {
            assert!(model.forge.connection_ready());
            model.set_forge_token(None, cx)
        });
        cx.run_until_parked();
        cx.foreground_executor().block_test(logout).unwrap();
        model.read_with(cx, |model, _| {
            assert!(!model.forge.connection_ready());
            assert!(model.forge.prs.is_none());
        });
    }
}
