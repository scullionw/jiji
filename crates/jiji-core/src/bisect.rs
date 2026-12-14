//! Interactive bisection. A checkpoint stores choices, never commands,
//! working tree files, subprocess output or checkout locations.
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{process, BackendError};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Range {
    Between { good: String, bad: String },
    Revset(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Mark {
    Good,
    Bad,
    Skip,
}

impl Mark {
    pub fn label(self) -> &'static str {
        match self {
            Self::Good => "Good",
            Self::Bad => "Bad",
            Self::Skip => "Skip",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoint {
    pub range: Range,
    pub(crate) operation: String,
    pub(crate) fingerprint: String,
    pub answers: Vec<(String, Mark)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Revision {
    pub commit: String,
    pub change: String,
    pub title: String,
    pub conflict: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Test {
        candidate: Revision,
        remaining: usize,
    },
    Done {
        bad: Vec<Revision>,
        uncertain: Vec<Revision>,
    },
}

/// One independent, disposable tree per step. Running the same command
/// twice on a step reuses build products. The next step starts clean.
#[derive(Debug)]
pub struct Checkout {
    pub(crate) commit: String,
    pub(crate) folder: Option<tempfile::TempDir>,
    pub(crate) keep: AtomicBool,
}

impl Drop for Checkout {
    fn drop(&mut self) {
        if self.keep.load(Ordering::Acquire) {
            if let Some(folder) = self.folder.take() {
                let _ = folder.keep();
            }
        }
    }
}

#[derive(Debug)]
pub struct TestResult {
    pub mark: Option<Mark>,
    pub status: String,
    pub output: String,
}

impl Checkout {
    pub fn id(&self) -> &str {
        &self.commit
    }

    pub fn directory(&self) -> &Path {
        self.folder.as_ref().unwrap().path()
    }

    pub fn keep(&self) {
        self.keep.store(true, Ordering::Release);
    }
    pub fn kept(&self) -> bool {
        self.keep.load(Ordering::Acquire)
    }

    pub fn run(
        &self,
        script: &str,
        timeout: Duration,
        cancel: &AtomicBool,
    ) -> Result<TestResult, BackendError> {
        let error = |s: &str| BackendError::MutationFailed(s.to_owned());
        if script.trim().is_empty() || script.contains('\0') {
            return Err(error("Enter a test command."));
        }
        #[cfg(unix)]
        let mut command = {
            let mut child = Command::new("/bin/sh");
            child.arg("-c").arg(script);
            child
        };
        #[cfg(windows)]
        let mut command = {
            use std::os::windows::process::CommandExt as _;
            let root =
                std::env::var_os("SystemRoot").ok_or_else(|| error("Missing SystemRoot."))?;
            let mut child = Command::new(Path::new(&root).join("System32/cmd.exe"));
            child
                .args(["/D", "/S", "/C"])
                .raw_arg(format!("\"{script}\""));
            child
        };
        command
            .current_dir(self.directory())
            .env("JIJI_BISECT_COMMIT", &self.commit)
            .env("GIT_CEILING_DIRECTORIES", self.directory())
            .env("GIT_TERMINAL_PROMPT", "0")
            .env_remove("GIT_DIR")
            .env_remove("GIT_INDEX_FILE")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("JJ_REPO");
        let output = process::run(&mut command, None, 64 * 1024, timeout, cancel)
            .map_err(|e| error(&format!("Could not run test. {e}")))?;
        let mark = if output.stopped.is_some() || cancel.load(Ordering::Acquire) {
            None
        } else {
            match output.status.code() {
                Some(0) => Some(Mark::Good),
                Some(1..=124) => Some(Mark::Bad),
                Some(125) => Some(Mark::Skip),
                // The shell can report a missing/unusable command (126/127)
                // or encode a child's signal as an ordinary exit (128 + n).
                _ => None,
            }
        };
        let status = output
            .stopped
            .map(String::from)
            .unwrap_or_else(|| output.status.to_string());
        Ok(TestResult {
            mark,
            status,
            output: output.text(),
        })
    }
}
