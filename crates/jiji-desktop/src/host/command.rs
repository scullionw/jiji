use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use jiji_core::process::{self, Output};

use super::{CommandError, Host, HostResult};

pub struct CommandResult {
    pub output: Output,
    pub refresh_error: Option<String>,
}

impl Host {
    pub fn run_jj(
        &self,
        path: &str,
        expected: &str,
        line: &str,
        cancel: &AtomicBool,
    ) -> HostResult<CommandResult> {
        let error = |msg: String| CommandError::new("jj_command", msg);
        let args = process::jj_args(line).map_err(error)?;
        let root = Path::new(path);
        let snapshot = self.require_open(path)?;
        if snapshot.backend != "jj-lib" {
            return Err(error("This command requires a local jj repository.".into()));
        }
        let _lock = self.workflow_lock(path)?;
        let head = self.backend_for(root).open(root)?;
        if head.repo_path != path || head.operations.first().is_none_or(|op| op.id != expected) {
            let _ = self.load_and_publish(path);
            return Err(error(
                "Repository changed. Review the current state and run again.".into(),
            ));
        }
        let mut command = process::jj_command(root, &args).map_err(|e| error(e.to_string()))?;
        let result = process::run(
            &mut command,
            None,
            64 * 1024,
            Duration::from_secs(120),
            cancel,
        );
        // Even a cancelled command or nonzero exit may have changed refs.
        let refresh_error = self.load_and_publish(path).err().map(|e| e.message);
        Ok(CommandResult {
            output: result.map_err(|e| error(e.to_string()))?,
            refresh_error,
        })
    }
}
