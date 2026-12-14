//! A small local navigation protocol between the desktop and the CLI.
//! A private per-launch socket avoids TCP, idle polling and stale commands.
//! No shell, mutation, credential or filesystem primitives are exposed.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc, Arc,
};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(windows)]
use uds_windows::{UnixListener, UnixStream};

const POINTER: &str = "desktop-v1.json";
const LIMIT: usize = 64 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Open,
    Selection,
    Select {
        commit: String,
        path: Option<String>,
    },
    Revset {
        expression: String,
    },
    Overview,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Request {
    pub root: PathBuf,
    pub action: Action,
}

impl Request {
    fn checked(mut self) -> Result<Self, String> {
        if !self.root.is_absolute() {
            return Err("Select a local jj workspace.".into());
        }
        self.root = self
            .root
            .canonicalize()
            .map_err(|_| "The workspace is no longer available.")?;
        if !self.root.join(".jj").is_dir() {
            return Err("Open a jj workspace first.".into());
        }
        match &self.action {
            Action::Select { commit, path } => {
                if !matches!(commit.len(), 40 | 64)
                    || !commit.bytes().all(|b| b.is_ascii_hexdigit())
                {
                    return Err("A full commit ID is required.".into());
                }
                if path.as_ref().is_some_and(|s| {
                    s.len() > 8192
                        || s.contains('\0')
                        || s.split('/').any(|p| matches!(p, "" | "." | ".."))
                }) {
                    return Err("Expected a changed repository-relative path.".into());
                }
            }
            Action::Revset { expression }
                if expression.trim().is_empty()
                    || expression.len() > 4096
                    || expression.contains('\0') =>
            {
                return Err("Give a non-empty revset of at most 4096 bytes.".into());
            }
            _ => {}
        }
        Ok(self)
    }
}

pub type Reply = Result<Value, String>;

pub struct Call {
    pub request: Request,
    pub reply: mpsc::SyncSender<Reply>,
    pub deadline: std::time::Instant,
}

#[derive(Serialize, Deserialize)]
struct Endpoint {
    socket: PathBuf,
}

fn locate(dir: &Path) -> io::Result<PathBuf> {
    let pointer = fs::File::open(dir.join(POINTER))?;
    let endpoint: Endpoint = serde_json::from_reader(pointer.take(8192))?;
    let path = endpoint.socket;
    if !path.is_absolute()
        || path.file_name().is_none_or(|s| s != "nav.sock")
        || !path
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|s| s.starts_with("jiji-ui-"))
    {
        return Err(io::Error::other("Invalid desktop endpoint."));
    }
    Ok(path)
}

fn send<T: Serialize>(stream: &mut UnixStream, object: &T) -> io::Result<()> {
    let mut bytes = serde_json::to_vec(object)?;
    if bytes.len() >= LIMIT {
        return Err(io::Error::other("Desktop message too long."));
    }
    bytes.push(b'\n');
    stream.write_all(&bytes)
}

fn read<T: serde::de::DeserializeOwned>(stream: &mut UnixStream) -> io::Result<T> {
    let mut line = Vec::new();
    BufReader::new(stream.take(LIMIT as u64)).read_until(b'\n', &mut line)?;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::other("Incomplete desktop message."));
    }
    Ok(serde_json::from_slice(&line)?)
}

pub fn request(dir: &Path, request: Request) -> io::Result<Reply> {
    let mut stream = UnixStream::connect(locate(dir)?)?;
    stream.set_read_timeout(Some(TIMEOUT + Duration::from_secs(1)))?;
    stream.set_write_timeout(Some(Duration::from_secs(3)))?;
    send(&mut stream, &request)?;
    read(&mut stream)
}

/// Serializes compare-and-unlink against a second instance publishing
/// a new endpoint in the same profile.
fn pointer_lock(dir: &Path) -> io::Result<fs::File> {
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("desktop-v1.lock"))?;
    file.lock()?;
    Ok(file)
}

pub struct Listener {
    endpoint: PathBuf,
    stop: Arc<AtomicBool>,
}

impl Listener {
    pub fn start(dir: &Path, dispatch: impl Fn(Call) + Send + 'static) -> io::Result<Self> {
        fs::create_dir_all(dir)?;
        let mut options = tempfile::Builder::new();
        options.prefix("jiji-ui-").rand_bytes(18);
        #[cfg(unix)]
        let temp = {
            use std::os::unix::fs::PermissionsExt as _;
            // Long application support paths don't fit in sockaddr_un.
            options
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/tmp")?
        };
        #[cfg(windows)]
        let temp = options.tempdir()?;
        let endpoint = temp.path().join("nav.sock");
        let listener = UnixListener::bind(&endpoint)?;
        let stop = Arc::new(AtomicBool::new(false));
        let guard = Self {
            endpoint: endpoint.clone(),
            stop: stop.clone(),
        };
        let _lock = pointer_lock(dir)?;
        let pointer = dir.join(POINTER);
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(file.as_file_mut(), &Endpoint { socket: endpoint })?;
        let dir = dir.to_owned();
        std::thread::Builder::new()
            .name("jiji-desktop-requests".into())
            .spawn(move || {
                for stream in listener.incoming() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let mut stream = match stream {
                        Ok(s) => s,
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    };
                    let reply = handle(&mut stream, &dispatch);
                    if !stop.load(Ordering::Acquire) {
                        let _ = send(&mut stream, &reply);
                    } else {
                        break;
                    }
                }
                drop(listener);
                // Do not remove a newer instance's discovery file.
                if let Ok(_lock) = pointer_lock(&dir) {
                    if locate(&dir).ok().as_deref() == Some(&temp.path().join("nav.sock")) {
                        let _ = fs::remove_file(dir.join(POINTER));
                    }
                }
                drop(temp);
            })?;
        file.persist(pointer)?;
        Ok(guard)
    }
}

fn handle(stream: &mut UnixStream, dispatch: &impl Fn(Call)) -> Reply {
    let timeout = Some(Duration::from_secs(3));
    stream
        .set_read_timeout(timeout)
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(timeout)
        .map_err(|e| e.to_string())?;
    let request = read::<Request>(stream)
        .map_err(|e| e.to_string())?
        .checked()?;
    let (reply, rx) = mpsc::sync_channel(1);
    dispatch(Call {
        request,
        reply,
        deadline: std::time::Instant::now() + TIMEOUT,
    });
    rx.recv_timeout(TIMEOUT)
        .map_err(|_| "The desktop did not answer in time.".to_owned())?
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.endpoint);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn messages_are_bounded_checked_and_tied_to_one_profile() {
        let root = tempfile::tempdir().unwrap();
        let profile = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join(".jj")).unwrap();
        let listener = Listener::start(profile.path(), |call| {
            assert!(matches!(call.request.action, Action::Selection));
            call.reply.send(Ok(json!("connected"))).unwrap();
        })
        .unwrap();
        let ask = |action| {
            request(
                profile.path(),
                Request {
                    root: root.path().to_owned(),
                    action,
                },
            )
        };
        assert_eq!(ask(Action::Selection).unwrap().unwrap(), "connected");
        for action in [
            Action::Select {
                commit: "@".into(),
                path: None,
            },
            Action::Select {
                commit: "0".repeat(40),
                path: Some("../escape".into()),
            },
            Action::Revset {
                expression: "".into(),
            },
        ] {
            assert!(ask(action).unwrap().is_err());
        }
        assert!(request(
            root.path(),
            Request {
                root: root.path().to_owned(),
                action: Action::Selection
            }
        )
        .is_err());
        let _second = Listener::start(profile.path(), |call| {
            let _ = call.reply.send(Ok(json!("second")));
        })
        .unwrap();
        drop(listener);
        assert_eq!(ask(Action::Selection).unwrap().unwrap(), "second");
    }
}
