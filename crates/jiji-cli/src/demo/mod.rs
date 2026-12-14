//! A complete, disposable stack walkthrough. Run in a private child so
//! neither the user's Git environment nor jj settings affect the exercise.
mod origin;
mod steps;
mod workspace;

use jiji_core::{process, snapshot::ChangeDiff};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DemoState {
    Local,
    Failing,
    Passing,
    Landed,
}

/// A snapshot from the private worker. The desktop can display the exact
/// diff long after the branch has been rewritten or the checkout removed.
#[derive(Debug, Deserialize, Serialize)]
pub struct DemoChange {
    pub title: String,
    pub number: Option<u64>,
    pub state: DemoState,
    pub diff: ChangeDiff,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct DemoStep {
    pub title: String,
    pub body: String,
    pub evidence: Vec<String>,
    /// In landing order, bottom of the stack first.
    pub changes: [DemoChange; 2],
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DemoReport {
    pub original: ChangeDiff,
    pub steps: Vec<DemoStep>,
    pub checkpoints: Vec<String>,
    pub commits: Vec<String>,
    pub operations: Vec<String>,
}

impl DemoReport {
    fn add(&mut self, title: &str, body: &str, evidence: Vec<String>, changes: [DemoChange; 2]) {
        self.steps.push(DemoStep {
            title: title.into(),
            body: body.into(),
            evidence,
            changes,
        });
    }

    fn text(&self) -> String {
        use std::fmt::Write;
        let mut s = String::from("Metro · Offline stack walkthrough\nDisposable jj and Git repositories. Pull requests and CI are simulated.\n");
        for (index, step) in self.steps.iter().enumerate() {
            writeln!(s, "\n{}. {}\n{}", index + 1, step.title, step.body).unwrap();
            for line in &step.evidence {
                writeln!(s, "   {line}").unwrap();
            }
        }
        s
    }
}

const WORKER: &str = "JIJI_STACK_DEMO_CHILD";

/// Invoke only this executable and the local Git installation. Every
/// checkout, ref, config, watch lock, review and temporary file lives in
/// the private directory, including on cancellation of the worker.
pub fn stack_demo(cancel: &AtomicBool) -> Result<DemoReport, String> {
    let worker = || -> std::io::Result<process::Output> {
        let home = tempfile::Builder::new()
            .prefix("jiji-local-stack-")
            .tempdir()?;
        let root = jiji_core::canonicalize_path(home.path())?;
        let config = root.join("config");
        std::fs::write(&config, "")?;
        let mut command = std::process::Command::new(std::env::current_exe()?);
        command
            .env_clear()
            .current_dir(&root)
            .args(["demo", "--json"]);
        let paths = std::env::var_os("PATH").unwrap_or_default();
        let dirs = std::env::split_paths(&paths).filter(|p| p.is_absolute());
        command.env(
            "PATH",
            std::env::join_paths(dirs).map_err(std::io::Error::other)?,
        );
        for key in ["SystemRoot", "WINDIR", "COMSPEC", "PATHEXT"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
        for key in [
            "HOME",
            "USERPROFILE",
            "APPDATA",
            "LOCALAPPDATA",
            "XDG_CONFIG_HOME",
            "XDG_DATA_HOME",
            "XDG_CACHE_HOME",
            "JIJI_DATA_DIR",
            "TMPDIR",
            "TEMP",
            "TMP",
        ] {
            command.env(key, &root);
        }
        command
            .env(WORKER, &root)
            .env("JIJI_OFFLINE", "1")
            .env("JJ_CONFIG", &config)
            .env("GIT_CONFIG_GLOBAL", &config)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_ALLOW_PROTOCOL", "file")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("GIT_AUTHOR_NAME", "Metro Team")
            .env("GIT_AUTHOR_EMAIL", "team@metro.example")
            .env("GIT_COMMITTER_NAME", "Metro Team")
            .env("GIT_COMMITTER_EMAIL", "team@metro.example")
            .env("LC_ALL", "C");
        process::run(
            &mut command,
            None,
            512 * 1024,
            Duration::from_secs(90),
            cancel,
        )
    };
    let result = worker().map_err(|err| err.to_string())?;
    if !result.success() || result.truncated {
        let reason = result
            .stopped
            .map(str::to_owned)
            .unwrap_or_else(|| result.text());
        let message = serde_json::from_str::<serde_json::Value>(&reason)
            .ok()
            .and_then(|v| v["error"]["message"].as_str().map(str::to_owned))
            .unwrap_or(reason);
        return Err(format!(
            "Could not finish the offline walkthrough. {}",
            message.trim()
        ));
    }
    serde_json::from_slice(&result.stdout).map_err(|e| format!("Invalid demo report. {e}"))
}

pub(super) fn run(out: &mut crate::output::Output) -> crate::Result<i32> {
    let report = if let Some(root) = std::env::var_os(WORKER) {
        // Never accept a caller's Git context as the private worker.
        let root = Path::new(&root);
        if !root.is_absolute()
            || !root
                .file_name()
                .is_some_and(|s| s.to_string_lossy().starts_with("jiji-local-stack-"))
            || jiji_core::canonicalize_path(std::env::current_dir()?)? != root
            || ["HOME", "TMPDIR", "JIJI_DATA_DIR"]
                .iter()
                .any(|key| std::env::var_os(key).as_deref() != Some(root.as_os_str()))
            || [
                "GIT_DIR",
                "GIT_WORK_TREE",
                "GIT_CONFIG_COUNT",
                "GIT_INDEX_FILE",
            ]
            .iter()
            .any(|key| std::env::var_os(key).is_some())
            || std::env::var("GIT_ALLOW_PROTOCOL").as_deref() != Ok("file")
        {
            return Err(crate::Error::new(
                "demo_failed",
                "Invalid walkthrough environment.",
            ));
        }
        steps::walk()?
    } else {
        stack_demo(&AtomicBool::new(false)).map_err(|e| crate::Error::new("demo_failed", e))?
    };
    out.emit(&report, report.text())?;
    Ok(0)
}

fn git(dir: &Path, args: &[&str]) -> Result<String, jiji_forge::ForgeError> {
    let failure =
        |message| jiji_forge::ForgeError::Plan(format!("Local Git {} failed. {message}", args[0]));
    let output = (|| {
        let mut cmd = std::process::Command::new(process::executable("git")?);
        cmd.current_dir(dir).arg("--git-dir=.").args(args);
        process::run(
            &mut cmd,
            None,
            65536,
            Duration::from_secs(10),
            &AtomicBool::new(false),
        )
    })()
    .map_err(|e| failure(e.to_string()))?;
    if !output.success() || output.truncated {
        return Err(failure(output.text()));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim_end().into())
}
