//! One request in flight per SSH process. A lost response ends the session.
//! A later request can never accidentally consume the previous reply.
use std::io::{self, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use super::{failed, Result};
use crate::{process, BackendError};

pub(super) const VERSION: u32 = 1;
const MAX_FRAME: usize = 96 << 20;
const TIMEOUT: Duration = Duration::from_secs(90);
const HANDSHAKE: Duration = Duration::from_secs(18);

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub method: String,
    pub args: serde_json::Value,
    pub expected: Option<String>,
}

#[derive(Serialize, Deserialize)]
enum Reply<T> {
    Data(T),
    Error { code: String, reason: String },
}

fn frame(reader: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut prefix = [0; 4];
    if reader.read(&mut prefix[..1])? == 0 {
        return Ok(None);
    }
    reader.read_exact(&mut prefix[1..])?;
    let size = u32::from_be_bytes(prefix) as usize;
    if size == 0 || size > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Invalid SSH frame. Check for shell startup output.",
        ));
    }
    let mut data = vec![0; size];
    reader.read_exact(&mut data)?;
    Ok(Some(data))
}

fn send(writer: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Oversized SSH frame.",
        ));
    }
    writer.write_all(&(data.len() as u32).to_be_bytes())?;
    writer.write_all(data)?;
    writer.flush()
}

struct Buffer(Vec<u8>);
impl Write for Buffer {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > MAX_FRAME - self.0.len() {
            return Err(io::Error::other(
                "This response exceeds the 96 MiB SSH limit.",
            ));
        }
        self.0.extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn reply<T: Serialize>(data: T) -> Result<Vec<u8>> {
    let mut out = Buffer(Vec::new());
    serde_json::to_writer(&mut out, &Reply::Data(data)).map_err(failed)?;
    Ok(out.0)
}

pub(super) fn serve(
    mut input: impl Read,
    mut output: impl Write,
    mut dispatch: impl FnMut(Request) -> Result<Vec<u8>>,
) -> io::Result<()> {
    while let Some(bytes) = frame(&mut input)? {
        let response = match dispatch(serde_json::from_slice(&bytes)?) {
            Ok(data) => data,
            Err(err) => {
                let reason = match &err {
                    BackendError::RevsetInvalid(text)
                    | BackendError::StaleWorkspace(text)
                    | BackendError::MutationFailed(text)
                    | BackendError::ChangeMissing(text)
                    | BackendError::ImmutableChange(text) => text.clone(),
                    _ => err.to_string(),
                };
                serde_json::to_vec(&Reply::<()>::Error {
                    code: err.code().into(),
                    reason,
                })?
            }
        };
        send(&mut output, &response)?;
    }
    Ok(())
}

pub(super) const OPTIONS: &[&str] = &[
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
        "-oForwardAgent=no",
        "-oForwardX11=no",
        "-oControlMaster=no",
        "-oControlPath=none",
        "-oPermitLocalCommand=no",
        "-oRemoteCommand=none",
        "-oConnectTimeout=10",
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=2",
        "-oUpdateHostKeys=no",
        "-oCompression=yes",
];

pub(super) fn ssh(host: &str, script: &str) -> Result<Command> {
    super::validate_host(host)?;
    let mut cmd = Command::new(process::executable("ssh").map_err(failed)?);
    process::isolate(&mut cmd);
    cmd.env("SSH_ASKPASS_REQUIRE", "never")
        .args(["-T", "-x", "-a"])
        .args(OPTIONS)
        .args(["--", host, script]);
    Ok(cmd)
}

type Exchange = (Vec<u8>, mpsc::Sender<io::Result<Vec<u8>>>);

struct State {
    child: Option<Child>,
    error: Option<String>,
}

pub(super) struct Wire {
    state: Mutex<State>,
    sender: Mutex<mpsc::Sender<Exchange>>,
    diagnostics: Arc<Mutex<Vec<u8>>>,
}

impl Wire {
    pub fn connect(host: &str, script: &str) -> Result<Self> {
        Self::spawn(&mut ssh(host, script)?)
    }

    pub(super) fn spawn(cmd: &mut Command) -> Result<Self> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(failed)?;
        let mut input = child.stdin.take().unwrap();
        let mut output = child.stdout.take().unwrap();
        let mut errors = child.stderr.take().unwrap();
        let diagnostics = Arc::new(Mutex::new(Vec::new()));
        let tail = diagnostics.clone();
        std::thread::spawn(move || {
            let mut buf = [0; 2048];
            while let Ok(n) = errors.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut last = tail.lock().unwrap();
                last.extend_from_slice(&buf[..n]);
                let excess = last.len().saturating_sub(4096);
                last.drain(..excess);
            }
        });
        let (sender, queue) = mpsc::channel::<Exchange>();
        std::thread::spawn(move || {
            for (request, answer) in queue {
                let response = send(&mut input, &request).and_then(|()| {
                    frame(&mut output)?.ok_or_else(|| {
                        io::Error::new(io::ErrorKind::UnexpectedEof, "SSH connection closed")
                    })
                });
                let done = response.is_err();
                if answer.send(response).is_err() || done {
                    break;
                }
            }
        });
        Ok(Self {
            state: Mutex::new(State {
                child: Some(child),
                error: None,
            }),
            sender: Mutex::new(sender),
            diagnostics,
        })
    }

    pub fn error(&self) -> Option<String> {
        self.state.lock().unwrap().error.clone()
    }

    pub fn close(&self, reason: String) -> BackendError {
        let mut state = self.state.lock().unwrap();
        if let Some(mut child) = state.child.take() {
            process::stop(&mut child);
            let _ = child.wait();
        }
        failed(state.error.get_or_insert(reason))
    }

    fn lost(&self, reason: impl std::fmt::Display, write: bool) -> BackendError {
        let diagnostics = self.diagnostics.lock().unwrap();
        let detail: String = String::from_utf8_lossy(&diagnostics)
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        let mut message = reason.to_string();
        if !detail.trim().is_empty() {
            message = format!("{message}. {}", detail.trim());
        }
        drop(diagnostics);
        if write {
            message = format!(
                "The write may have completed. Reconnect and check before retrying. {message}"
            );
            // A disconnect button can race the write.
            self.state.lock().unwrap().error = Some(message.clone());
        }
        self.close(message)
    }

    pub fn call<T: DeserializeOwned>(
        &self,
        method: &str,
        args: impl Serialize,
        expected: Option<String>,
    ) -> Result<T> {
        let sender = self.sender.lock().unwrap();
        if let Some(error) = self.error() {
            return Err(failed(error));
        }
        let write = expected.is_some() || method == "initialize";
        let bytes = serde_json::to_vec(&Request {
            method: method.into(),
            args: serde_json::to_value(args).map_err(failed)?,
            expected,
        })
        .map_err(failed)?;
        if bytes.len() > MAX_FRAME {
            return Err(failed("This request exceeds the 96 MiB SSH limit."));
        }
        let (answer, response) = mpsc::channel();
        sender
            .send((bytes, answer))
            .map_err(|_| self.lost("SSH stopped", false))?;
        let timeout = if method == "hello" {
            HANDSHAKE
        } else {
            TIMEOUT
        };
        let bytes = response
            .recv_timeout(timeout)
            .map_err(|e| self.lost(e, write))?
            .map_err(|e| self.lost(e, write))?;
        match serde_json::from_slice(&bytes).map_err(|e| self.lost(e, write))? {
            Reply::Data(data) => Ok(data),
            Reply::Error { code, reason } => Err(match code.as_str() {
                "revset_invalid" => BackendError::RevsetInvalid(reason),
                "stale_workspace" => BackendError::StaleWorkspace(reason),
                "plan_stale" => BackendError::StalePreview,
                "immutable_change" => BackendError::ImmutableChange(reason),
                "change_missing" => BackendError::ChangeMissing(reason),
                _ => failed(reason),
            }),
        }
    }
}

impl Drop for Wire {
    fn drop(&mut self) {
        self.close("Disconnected.".into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn length_is_checked_before_allocating_and_partial_frames_fail() {
        assert!(frame(&mut [].as_slice()).unwrap().is_none());
        for prefix in [
            &[0, 0][..],
            &[0, 0, 0, 0],
            &[255, 255, 255, 255],
            &[0, 0, 0, 4, 1],
        ] {
            assert!(frame(&mut &prefix[..]).is_err());
        }
        let mut bytes = vec![];
        send(&mut bytes, b"one").unwrap();
        send(&mut bytes, b"two").unwrap();
        let mut input = bytes.as_slice();
        assert_eq!(frame(&mut input).unwrap().unwrap(), b"one");
        assert_eq!(frame(&mut input).unwrap().unwrap(), b"two");
        assert!(frame(&mut input).unwrap().is_none());
    }

    #[cfg(unix)]
    #[test]
    fn missing_write_reply_is_terminal_and_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let mut script = Command::new("/bin/sh");
        process::isolate(&mut script);
        script
            .current_dir(dir.path())
            .args(["-c", "dd bs=1 count=4 of=seen 2>/dev/null"]);
        let peer = Wire::spawn(&mut script).unwrap();
        let result = peer.call::<()>("write", (), Some("expected".to_owned()));
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("may have completed"));
        assert!(peer.call::<()>("hello", VERSION, None).is_err());
        assert_eq!(std::fs::metadata(dir.path().join("seen")).unwrap().len(), 4);
    }

    #[test]
    fn config_suggestions_are_literal_and_never_commands() {
        use crate::remote::{aliases, validate_host};
        for bad in [
            "", "@host", "user@", "-V", "a@-o", "a@h@h", "host\n", "h:1 x", "h#b", "host;ls",
            "~/foo", "%h",
        ] {
            assert!(validate_host(bad).is_err(), "{bad}");
        }
        for ok in [
            "host",
            "me@build.example.net",
            "dev-01",
            "team_ci",
            "admin@::1",
        ] {
            validate_host(ok).unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config");
        std::fs::write(&path, "Host alpha * !bad # name\n  HostName example.org\nMatch exec \"false\"\nHOST=bravo alpha\nHost \"kilo\" ?\nInclude any\nHost one;two\n").unwrap();
        assert_eq!(aliases(&path), ["alpha", "bravo", "kilo"]);
    }
}
