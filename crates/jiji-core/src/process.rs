//! Noninteractive child processes. Commands and arguments stay separate.
//! Drain both pipes even after the display budget is exhausted, so a
//! verbose child can finish, and never log arguments, input or output.
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::time::{Duration, Instant};

#[derive(Debug)]
pub struct Output {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub truncated: bool,
    pub stopped: Option<&'static str>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.status.success() && self.stopped.is_none()
    }

    pub fn text(&self) -> String {
        let mut text = String::from_utf8_lossy(&self.stdout).into_owned();
        if !self.stderr.is_empty() {
            if !text.is_empty() && !text.ends_with('\n') {
                text.push('\n');
            }
            text.push_str(&String::from_utf8_lossy(&self.stderr));
        }
        if self.truncated {
            text.push_str("\n… Output truncated.");
        }
        text
    }
}

/// Only search absolute PATH entries, so changing the working directory
/// to the checkout cannot make a file in the checkout the program.
pub fn executable(name: &str) -> io::Result<PathBuf> {
    if name.is_empty() || name.contains(['/', '\\']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Expected an executable name",
        ));
    }
    let file = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .filter(|p| p.is_absolute())
        .map(|p| p.join(&file))
        .find(|p| {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                p.metadata()
                    .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            }
            #[cfg(not(unix))]
            {
                p.is_file()
            }
        })
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Could not find {file} on PATH."),
            )
        })
}

pub fn jj_args(input: &str) -> Result<Vec<String>, String> {
    if input.contains(['\n', '\r', '\0']) {
        return Err("Enter a single jj command.".into());
    }
    let mut args = shlex::split(input).ok_or("Close the quotation marks in this command.")?;
    if args.first().is_some_and(|s| s == "jj") {
        args.remove(0);
    }
    if args.is_empty() {
        return Err("Enter a jj command, such as status.".into());
    }
    // This dialog is tied to the current tab. A different repository
    // must be opened separately so its result refreshes the right graph.
    if args
        .iter()
        .take_while(|s| s.as_str() != "--")
        .any(|a| a == "--repository" || a.starts_with("--repository=") || a.starts_with("-R"))
    {
        return Err("Open the other repository in a tab instead of passing -R.".into());
    }
    Ok(args)
}

pub fn jj_command(path: &Path, args: &[String]) -> io::Result<Command> {
    let mut command = Command::new(executable("jj")?);
    command
        .current_dir(path)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("JJ_EDITOR", "jiji-no-interactive-editor")
        .env("NO_COLOR", "1");
    if !args.iter().any(|s| s == "--no-pager") {
        command.arg("--no-pager");
    }
    command.args(args);
    Ok(command)
}

type Captured = io::Result<(Vec<u8>, bool)>;

fn drain(mut stream: impl Read + Send + 'static, limit: usize) -> mpsc::Receiver<Captured> {
    let (send, receive) = mpsc::channel();
    std::thread::spawn(move || {
        let mut read = || -> Captured {
            let mut data = Vec::new();
            stream
                .by_ref()
                .take(limit.saturating_add(1) as u64)
                .read_to_end(&mut data)?;
            let more = data.len() > limit;
            if more {
                data.truncate(limit);
                io::copy(&mut stream, &mut io::sink())?;
            }
            Ok((data, more))
        };
        let _ = send.send(read());
    });
    receive
}

pub(crate) fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        use rustix::process::{kill_process_group, Pid, Signal};
        if let Some(pid) = Pid::from_raw(child.id() as i32) {
            let _ = kill_process_group(pid, Signal::KILL);
        }
    }
    #[cfg(windows)]
    if let Some(root) = std::env::var_os("SystemRoot") {
        let _ = Command::new(PathBuf::from(root).join("System32/taskkill.exe"))
            .args(["/F", "/T", "/PID", &child.id().to_string()])
            .output();
    }
    let _ = child.kill();
}

pub(crate) fn isolate(command: &mut Command) {
    // Git can start ssh, which opens /dev/tty even with stdin redirected.
    // A background process group would stop on that read until our timeout.
    let noninteractive_git = command.get_envs().any(|(key, value)| {
        key == "GIT_TERMINAL_PROMPT" && value == Some(std::ffi::OsStr::new("0"))
    });
    if noninteractive_git {
        command.env("SSH_ASKPASS_REQUIRE", "never");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        if noninteractive_git {
            // SAFETY: setsid is async-signal-safe. It also gives the child
            // its own process group, as required by stop().
            unsafe {
                command.pre_exec(|| rustix::process::setsid().map(|_| ()).map_err(Into::into));
            }
        } else {
            command.process_group(0);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
}

/// Capture at most limit bytes per stream. Dropping the caller's UI
/// should set cancel if leaving a running command behind is undesirable.
pub fn run(
    command: &mut Command,
    input: Option<Vec<u8>>,
    limit: usize,
    timeout: Duration,
    cancel: &AtomicBool,
) -> io::Result<Output> {
    if cancel.load(Ordering::Acquire) {
        return Err(io::Error::new(io::ErrorKind::Interrupted, "Cancelled"));
    }
    isolate(command);
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdout = drain(child.stdout.take().expect("stdout is piped"), limit);
    let stderr = drain(child.stderr.take().expect("stderr is piped"), limit);
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("stdin is piped");
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let start = Instant::now();
    let mut stopped = None;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Err(e) => {
                stop(&mut child);
                let _ = child.wait();
                return Err(e);
            }
            _ => {}
        }
        if cancel.load(Ordering::Acquire) {
            stopped = Some("Cancelled");
        } else if start.elapsed() >= timeout {
            stopped = Some("Timed out");
        }
        if stopped.is_some() {
            stop(&mut child);
            break child.wait()?;
        }
        std::thread::sleep(Duration::from_millis(12));
    };
    // A tool might have left a descendant holding a pipe open.
    let receive = |r: mpsc::Receiver<Captured>| {
        r.recv_timeout(Duration::from_secs(2))
            .unwrap_or_else(|_| Ok((Vec::new(), true)))
    };
    let (stdout, out_more) = receive(stdout)?;
    let (stderr, err_more) = receive(stderr)?;
    Ok(Output {
        stdout,
        stderr,
        truncated: out_more || err_more,
        stopped,
        status,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn jj_arguments_are_literal_and_pinned_to_the_current_directory() {
        assert_eq!(
            jj_args(r#"jj log -r 'foo | bar' -T "a $HOME" ; echo"#).unwrap(),
            ["log", "-r", "foo | bar", "-T", "a $HOME", ";", "echo"]
        );
        for invalid in [
            "jj",
            "jj log -R /tmp",
            "status --repository=x",
            "log '",
            "log\nstatus",
        ] {
            assert!(jj_args(invalid).is_err());
        }
    }

    #[cfg(unix)]
    #[test]
    fn process_drains_large_writes_together_and_honors_timeouts() {
        let c = AtomicBool::new(false);
        let result = run(
            Command::new("/bin/sh").args(["-c", "cat; echo problem >&2; exit 7"]),
            Some(vec![b'a'; 300_000]),
            8,
            Duration::from_secs(3),
            &c,
        )
        .unwrap();
        assert_eq!(result.status.code(), Some(7));
        assert_eq!(result.stdout, b"aaaaaaaa");
        assert_eq!(result.stderr, b"problem\n");
        assert!(result.truncated);
        let result = run(
            Command::new("/bin/sleep").arg("30"),
            None,
            1024,
            Duration::from_millis(20),
            &c,
        )
        .unwrap();
        assert_eq!(result.stopped, Some("Timed out"));
        c.store(true, Ordering::Release);
        assert_eq!(
            run(
                &mut Command::new("not-a-program"),
                None,
                0,
                Duration::ZERO,
                &c
            )
            .unwrap_err()
            .kind(),
            io::ErrorKind::Interrupted
        );
    }
}
