use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiji_forge::*;
use serde_json::json;

use crate::{
    args::WatchArgs, output, output::Output, planning_snapshot, require_bookmark, resolve_head,
    vcs::LocalVcs, Error, ForgeContext, Result,
};

fn state_path(file: Option<&Path>) -> Result<PathBuf> {
    let path = file
        .map(Path::to_owned)
        .unwrap_or_else(|| prefs::data_dir().join(prefs::AUTOLAND));
    if path.is_dir() {
        return Err(Error::usage(
            "--state-file must name a file, not a directory",
        ));
    }
    Ok(path)
}

/// Exact workspace paths matter even when sibling workspaces share a lock.
/// Recognize the previous CLI file on read. Only an explicit watch writes.
pub fn saved_jobs(repo: &Path, file: Option<&Path>) -> Result<(PathBuf, Vec<AutoLandRecord>)> {
    let path = state_path(file)?;
    let read = |path: &Path| -> Result<Vec<AutoLandRecord>> {
        let mut records = read_autoland_records(path).map_err(|err| {
            Error::new(
                "invalid_state_file",
                format!("Cannot read {}: {err}", path.display()),
            )
        })?;
        records.retain(|r| Path::new(&r.repo_path) == repo);
        Ok(records)
    };
    let mut jobs = read(&path)?;
    if file.is_none() {
        for old in read(&repo.join(".jj/jiji/cli-autoland.json"))? {
            if !jobs
                .iter()
                .any(|r| r.state.head_bookmark == old.state.head_bookmark)
            {
                jobs.push(old);
            }
        }
    }
    Ok((path, jobs))
}

fn initial_state(
    records: &[AutoLandRecord],
    target: &ForgeRepo,
    repo: &str,
    head: &str,
    args: &WatchArgs,
) -> Result<AutoLandState> {
    let mut state = if args.resume {
        let record = records
            .iter()
            .find(|r| r.is_for(repo, head))
            .ok_or_else(|| {
                Error::usage(format!(
                    "No saved watch for {head}; omit --resume to start one"
                ))
            })?;
        if matches!(record.state.phase, AutoLandPhase::Done) {
            return Err(Error::usage(
                "This saved stack already landed; omit --resume to start a new watch",
            ));
        }
        AutoLandState::resumed(record.state.clone())
    } else {
        AutoLandState::queued(head, target.clone())
    };
    state.options = args.land.rules.apply(state.options);
    Ok(state)
}

pub fn run(vcs: &LocalVcs, args: WatchArgs, out: &mut Output) -> Result<i32> {
    let writer = if args.land.write.dry_run {
        None
    } else {
        Some(MutationLock::acquire(&vcs.path)?)
    };
    let snapshot = planning_snapshot(vcs, args.land.write.dry_run)?;
    let forge = ForgeContext::connect(&snapshot)?;
    let head = require_bookmark(resolve_head(
        &snapshot,
        &forge.prs,
        args.land.write.head.as_deref(),
    )?)?;
    let file = args.state_file.as_deref();
    let (path, records) = if args.resume {
        saved_jobs(&vcs.path, file)?
    } else {
        (state_path(file)?, Vec::new())
    };
    let mut initial = initial_state(&records, &forge.repo, &snapshot.repo_path, &head, &args)?;
    initial.pin_repo(&forge.repo)?;
    // Preview uses the saved options too, with no record or lock file writes.
    if args.land.write.dry_run {
        let plan = forge.land_plan(&snapshot, &head, vcs, &initial.options)?;
        let exit = if plan.blockers.iter().any(|b| !b.wait) {
            3
        } else {
            0
        };
        out.emit(
            &json!({"plan": plan, "stateFile": path, "resuming": args.resume}),
            output::land_plan(&plan),
        )?;
        return Ok(exit);
    }
    let config = AutoLandConfig::for_watch(
        writer.as_ref().expect("a live watch holds the writer"),
        &head,
    )?;
    let stop = Arc::new(StopSignal::new());
    #[cfg(unix)]
    let signal_handle = {
        use signal_hook::{
            consts::{SIGINT, SIGTERM},
            iterator::Signals,
        };
        let mut signals = Signals::new([SIGINT, SIGTERM])?;
        let handle = signals.handle();
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            if signals.forever().next().is_some() {
                stop.stop();
            }
        });
        handle
    };
    // EOF in a pipeline is not a stop request. Enter is a convenience for
    // interactive terminals; Ctrl-C/SIGTERM also interrupt the engine's wait.
    if io::stdin().is_terminal() {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let mut line = String::new();
            if io::stdin().read_line(&mut line).is_ok_and(|n| n > 0) {
                stop.stop();
            }
        });
    }
    let mut failure = None;
    let mut publish = |state: &AutoLandState| {
        let result = AutoLandRecord::publish(&path, &snapshot.repo_path, state)
            .map_err(Error::from)
            .and_then(|_| out.event(state));
        if let Err(error) = result {
            if failure.is_none() {
                failure = Some(error);
            }
            stop.stop();
        }
    };
    // Fail before the engine starts if persistence cannot save the job.
    publish(&initial);
    drop(writer);
    let side = forge.land_side();
    let final_state = run_autoland(
        &forge.repo,
        initial,
        vcs,
        &*side,
        &forge,
        &config,
        &stop,
        &mut publish,
    );
    #[cfg(unix)]
    signal_handle.close();
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(match final_state.phase {
        AutoLandPhase::Done => 0,
        AutoLandPhase::Stopped => 130,
        _ => 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{Cli, Command};
    use clap::Parser;

    fn args(extra: &[&str]) -> WatchArgs {
        let parsed = Cli::try_parse_from(
            ["jiji", "watch", "topic"]
                .into_iter()
                .chain(extra.iter().copied()),
        )
        .unwrap();
        let Some(Command::Watch(args)) = parsed.command else {
            panic!("watch")
        };
        args
    }

    fn target() -> ForgeRepo {
        parse_github_url("origin", "https://github.com/o/r").unwrap()
    }

    #[test]
    fn stopped_watch_resumes_progress_and_saved_rules() {
        let mut state = AutoLandState::queued("topic", target());
        state.phase = AutoLandPhase::Stopped;
        state.rounds = 3;
        state.options = LandOptions {
            method: Some(MergeMethod::Merge),
            bypass: true,
        };
        let record = AutoLandRecord {
            repo_path: "/repo".into(),
            state,
            saved_at_ms: 10,
        };
        let resume = |flags: &[&str]| {
            let saved = std::slice::from_ref(&record);
            initial_state(saved, &target(), "/repo", "topic", &args(flags)).unwrap()
        };
        let resumed = resume(&["--resume"]);
        assert_eq!(resumed.rounds, 3);
        assert_eq!(resumed.options, record.state.options);
        assert!(matches!(resumed.phase, AutoLandPhase::Waiting { .. }));
        let resumed = resume(&["--resume", "--no-bypass", "--method", "auto"]);
        assert_eq!(resumed.options, LandOptions::default());
    }

    #[test]
    fn resume_never_substitutes_a_different_repo_or_head() {
        let record = AutoLandRecord {
            repo_path: "/other".into(),
            state: AutoLandState::queued("topic", target()),
            saved_at_ms: 0,
        };
        assert!(
            initial_state(&[record], &target(), "/repo", "topic", &args(&["--resume"])).is_err()
        );
        assert!(initial_state(&[], &target(), "/repo", "topic", &args(&["--resume"])).is_err());
    }
}
